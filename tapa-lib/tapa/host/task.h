// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include "tapa/base/task.h"

#include "tapa/host/coroutine.h"
#include "tapa/host/logging.h"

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

template <typename Param, typename Arg>
struct accessor {
  static Param access(Arg&& arg) { return arg; }
  static void access(frt::Instance& instance, int& idx, Arg&& arg) {
    static_assert(!is_memory_handle<std::decay_t<Param>> &&
                      !is_async_mmap<std::decay_t<Param>>,
                  "a kernel's memory parameter takes a tapa::read_only_mmap, "
                  "write_only_mmap, read_write_mmap or placeholder_mmap of its "
                  "element type (or mmaps of its count)");
    Param val = static_cast<Param>(arg);
    instance.SetScalarArg(idx++, &val, sizeof(val));
  }
};

template <typename T>
struct accessor<T, seq> {
  static T access(seq&& arg) { return arg.pos++; }
  static void access(frt::Instance& instance, int& idx, seq&& arg) {
    T val = static_cast<T>(arg.pos++);
    instance.SetScalarArg(idx++, &val, sizeof(val));
  }
};

void* allocate(size_t length);
void deallocate(void* addr, size_t length);

// Runs the kernel instance as a task; `on_finish` runs once it finished.
template <typename InstancePtr>
void schedule_frt_instance(InstancePtr instance,
                           std::function<void()> on_finish = {}) {
  schedule_cleanup([instance]() { instance->Kill(); });
  // Counted before the task is queued so a producer that blocks first sees
  // an instance in flight rather than "everything finished".
  note_frt_instance_scheduled();
  schedule(/*detach=*/false, [instance, on_finish]() {
    instance->WriteToDevice();
    instance->Exec();
    instance->ReadFromDevice();
    while (!instance->IsFinished()) {
      yield("frt::Instance() is not finished");
    }
    instance->Finish();
    note_frt_instance_finished();
    if (on_finish) on_finish();
  });
}

struct memory_use;

// One invoke of a hybrid run's top body, recorded instead of run.
struct recorded_invoke {
  bool detach;
  std::function<void()> functor;
  std::vector<stream_use> uses;
  std::vector<memory_use> memories;
  // Where it is made: the inlined instance whose body makes it (empty: the
  // top), and its index among that body's invokes (see `flatten`).
  std::string scope;
  int position = -1;
};

// Which end of an AI Engine task's async_mmap runs in software.
enum class memory_side {
  kMemory,  // the movers, serving the channels from host memory
  kTask,    // the bridge, carrying the task's own requests over them
  kBoth,
};

// One async_mmap argument of a recorded invoke.
struct memory_use {
  size_t param;  // the parameter's index
  // Serves it from host memory, as outside a hybrid run.
  std::function<void()> serve;
  // Adds the software tasks of `side` for the AI Engine port `crossing` to
  // `out`, their channels named after the kernel's streams; the result
  // tells them the task has returned.
  std::function<std::function<void()>(const frt::MemoryCrossing& crossing,
                                      memory_side side,
                                      std::vector<recorded_invoke>& out)>
      cross;
};

// The async_mmap arguments of an invoke; none for any other argument.
template <typename V>
struct memory_uses {
  static void collect(size_t, const V&, std::vector<memory_use>&) {}
};
template <typename T>
struct memory_uses<async_mmap<T>> {
  template <typename U>
  static std::shared_ptr<stream<U, 64>> channel(const std::string& name) {
    auto queue = std::make_shared<stream<U, 64>>();
    queue->set_name(name);
    return queue;
  }

  static void add(std::vector<recorded_invoke>& out,
                  std::function<void()> functor, std::vector<stream_use> uses) {
    recorded_invoke invoke;
    invoke.detach = false;
    invoke.functor = std::move(functor);
    invoke.uses = std::move(uses);
    out.push_back(std::move(invoke));
  }

  static void collect(size_t param, const async_mmap<T>& arg,
                      std::vector<memory_use>& out) {
    async_mmap<T> mem = arg;  // a copy shares the channels, and is not const
    memory_use use;
    use.param = param;
    use.serve = [mem]() mutable { mem.serve(); };
    // Only an element a 128-bit request lines up with crosses to the AI
    // Engine; tapacc rejects any other there, so only a PL task has one.
    if constexpr (sizeof(burst) % sizeof(T) == 0) use.cross = cross(mem);
    out.push_back(std::move(use));
  }

  static auto cross(async_mmap<T> mem) {
    return [mem](const frt::MemoryCrossing& crossing, memory_side side,
                 std::vector<recorded_invoke>& invokes) mutable {
      auto returned = std::make_shared<std::atomic<bool>>(false);
      const std::function<bool()> task_returned = [returned] {
        return returned->load(std::memory_order_acquire);
      };
      const bool task = side != memory_side::kMemory;
      const bool memory = side != memory_side::kTask;
      if (!crossing.read_requests.empty()) {
        auto requests = channel<burst>(crossing.read_requests);
        auto data = channel<T>(crossing.read_data);
        if (task) {
          add(invokes,
              [mem, requests, data, task_returned]() mutable {
                mem.bridge_reads(*requests, *data, task_returned);
              },
              {stream_access::use(*requests, /*task_reads=*/false),
               stream_access::use(*data, /*task_reads=*/true)});
        }
        if (memory) {
          add(invokes,
              [mem, requests, data] {
                auto server = async_mmap<T>::unscheduled(mem);
                server.serve_while([&](async_mmap<T>& memory) {
                  serve_reads(memory, *requests, *data);
                });
              },
              {stream_access::use(*requests, /*task_reads=*/true),
               stream_access::use(*data, /*task_reads=*/false)});
        }
      }
      if (!crossing.write_requests.empty()) {
        auto requests = channel<T>(crossing.write_requests);
        std::shared_ptr<stream<uint32_t, 64>> responses;
        std::vector<stream_use> task_uses{
            stream_access::use(*requests, /*task_reads=*/false)};
        std::vector<stream_use> memory_uses{
            stream_access::use(*requests, /*task_reads=*/true)};
        if (!crossing.write_responses.empty()) {
          responses = channel<uint32_t>(crossing.write_responses);
          task_uses.push_back(stream_access::use(*responses, true));
          memory_uses.push_back(stream_access::use(*responses, false));
        }
        if (task) {
          add(
              invokes,
              [mem, requests, responses, task_returned]() mutable {
                mem.bridge_writes(*requests, responses.get(), task_returned);
              },
              std::move(task_uses));
        }
        if (memory) {
          add(
              invokes,
              [mem, requests, responses] {
                auto server = async_mmap<T>::unscheduled(mem);
                server.serve_while([&](async_mmap<T>& memory) {
                  if (responses != nullptr) {
                    serve_writes(memory, *requests, *responses);
                  } else {
                    serve_writes(memory, *requests);
                  }
                });
              },
              std::move(memory_uses));
        }
      }
      return std::function<void()>(
          [returned] { returned->store(true, std::memory_order_release); });
    };
  }
};

// Collects the invokes of an upper task's body that a hybrid run runs to
// see them (see `hybrid_run`).
class hybrid_recorder {
 public:
  // The recorder of the body running now, or null.
  static hybrid_recorder* current();
  void record(recorded_invoke invoke) { invokes_.push_back(std::move(invoke)); }
  // Runs `body`, which records its invokes here instead of making them.
  std::vector<recorded_invoke> run(const std::function<void()>& body);

 private:
  std::vector<recorded_invoke> invokes_;
};

// Hybrid cosimulation of a kernel whose PL half leaves stream arguments to
// the host: an AI Engine design's PL kernel has one AXIS port per stream
// to or from the AI Engine. Runs `top_body` recording its invokes; an
// invoke that reads a stream the kernel writes, or writes one the kernel
// reads, is on the AI Engine side, and so is every invoke it shares a
// stream with that is not a kernel port. Those run in software, with the
// kernel's streams bound by name, alongside the kernel; the PL invokes run
// in the kernel. An AI Engine simulator is the other way around: live, the
// AI Engine side runs in it and everything else in software; replaying,
// everything runs in software and the simulator replays the streams (see
// `frt::AieSimulation`). An invoke of an upper task the kernel was built
// with inlined, because its tasks are on both sides, is replaced by the
// invokes its body records. An AI Engine task's async_mmap meets the
// kernel's streams through software tasks (see `memory_side`): the PL
// movers on host memory against an AI Engine simulator, a bridge of the
// task's requests against a PL kernel. A top with no PL task leaves the
// simulator its own stream arguments (GMIOs), bound as the caller set them
// (`top_streams`, by argument index); a replay binds copies of them
// instead: of what software simulation takes from each input and pushes
// on each output. Returns false, doing nothing, when the kernel leaves no
// stream to the host past the `bound_args` the caller set and does not
// replay its own.
bool hybrid_run(frt::Instance& instance, int bound_args,
                const std::map<int, stream_use>& top_streams,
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

template <typename T>
struct function_traits : public function_traits<decltype(&T::operator())> {};
template <typename R, typename... Args>
struct function_traits<R (*)(Args...)> {
  static_assert((check_task_parameter<Args>() && ...));
  using return_type = R;
  using params = std::tuple<Args...>;
};
template <typename C, typename R, typename... Args>
struct function_traits<R (C::*)(Args...) const>
    : function_traits<R (*)(Args...)> {};

template <typename F, typename = void>
struct is_callable : std::is_function<F> {};
template <typename F>
struct is_callable<F, std::void_t<decltype(&F::operator())>> : std::true_type {
};
template <typename F>
inline constexpr bool is_callable_v = is_callable<F>::value;

template <typename F>
struct invoker {
  using FuncType = std::decay_t<F>;
  using Params = typename function_traits<FuncType>::params;

  static_assert(
      std::is_same_v<void, typename function_traits<FuncType>::return_type>,
      "task function must return void");

  // `invoking` is the function whose body invokes, `name` the invoke's own
  // name ("" if it has none); they place the new instance (see
  // `instance_path`).
  template <typename... Args>
  static void invoke(InvokeMode mode, const char* invoking,
                     const std::string& name, F&& f, Args&&... args) {
    if (hybrid_recorder* recorder = hybrid_recorder::current()) {
      recorder->record(invoker::recorded(mode, std::forward<F>(f),
                                         std::index_sequence_for<Args...>{},
                                         std::forward<Args>(args)...));
      return;
    }
    const invoke_slot slot = next_invoke_slot(invoking, task_key(f), name);
    auto functor = invoker::functor_with_accessors(
        slot, std::forward<F>(f), std::index_sequence_for<Args...>{},
        std::forward<Args>(args)...);
    schedule(mode == InvokeMode::kDetach, std::move(functor), &slot);
  }

  template <typename... Args>
  static int64_t invoke(F&& f, const std::string& bitstream, Args&&... args) {
    if (bitstream.empty()) {
      LOG(INFO) << "running software simulation with TAPA library";
      const auto tic = std::chrono::steady_clock::now();
      f(std::forward<Args>(args)...);
      const auto toc = std::chrono::steady_clock::now();
      return std::chrono::duration_cast<std::chrono::nanoseconds>(toc - tic)
          .count();
    } else {
      return invoke_frt(f, bitstream, std::forward<Args>(args)...);
    }
  }

  // Sets the kernel arguments; returns how many it set. With `streams`,
  // also keeps the stream each stream argument binds (see `hybrid_run`).
  template <size_t... Is, typename... CapturedArgs>
  static int set_fpga_args(frt::Instance& instance,
                           std::map<int, stream_use>* streams,
                           std::index_sequence<Is...>, CapturedArgs&&... args) {
    int idx = 0;
    (set_fpga_arg<std::tuple_element_t<Is, Params>>(
         instance, idx, streams, std::forward<CapturedArgs>(args)),
     ...);
    return idx;
  }

 private:
  template <typename Param, typename Arg>
  static void set_fpga_arg(frt::Instance& instance, int& idx,
                           std::map<int, stream_use>* streams, Arg&& arg) {
    // A host stream passed whole has a stable argument index. An array
    // slice selects its channels only as the accessor advances its cursor.
    using Port = stream_port<std::decay_t<Param>>;
    if constexpr (Port::value) {
      using T = typename Port::element_type;
      if constexpr (std::is_base_of_v<basic_stream<T>, std::decay_t<Arg>>) {
        if (streams != nullptr) streams->emplace(idx, Port::use(arg));
      }
    }
    accessor<Param, Arg>::access(instance, idx, std::forward<Arg>(arg));
  }

  template <typename... Args>
  static int64_t invoke_frt(F&& f, const std::string& bitstream,
                            Args&&... args) {
    auto instance = frt::Instance(bitstream);

    scoped_frt_sigint_handler sigint_handler(instance);

    std::map<int, stream_use> streams;
    const int bound =
        set_fpga_args(instance, &streams, std::index_sequence_for<Args...>{},
                      std::forward<Args>(args)...);
    // The PL kernel TAPA builds for an AI Engine top carries the top's
    // stream arguments through rings to PLIOs: the top's tasks, which run in
    // software, take streams named after the PLIOs in place of the host's,
    // which feed the rings (see `hybrid_run`).
    std::map<int, std::string> plios;
    for (const frt::HostStream& stream : instance.HostStreams()) {
      if (stream.ring >= 0 && !stream.ring_count) {
        plios.emplace(stream.ring, stream.name);
      }
    }
    std::vector<std::shared_ptr<void>> substitutes;
    if (!hybrid_run(instance, bound, streams, [&] {
          on_plios(f, plios, substitutes, std::index_sequence_for<Args...>{},
                   args...);
        })) {
      instance.WriteToDevice();
      instance.Exec();
      instance.ReadFromDevice();
      instance.Finish();
    }

    return instance.ComputeTimeNanoSeconds();
  }

  // Calls `f` with each argument at an index in `plios`, a stream, replaced
  // by a stream of its own named after the PLIO, kept in `substitutes`. The
  // top of such a kernel takes no memory, so an argument's position is its
  // index.
  template <size_t... Is, typename... CapturedArgs>
  static void on_plios(F& f, const std::map<int, std::string>& plios,
                       std::vector<std::shared_ptr<void>>& substitutes,
                       std::index_sequence<Is...>, CapturedArgs&... args) {
    f(on_plio<std::tuple_element_t<Is, Params>>(static_cast<int>(Is), plios,
                                                substitutes, args)...);
  }

  template <typename Param, typename Arg>
  static Param on_plio(int index, const std::map<int, std::string>& plios,
                       std::vector<std::shared_ptr<void>>& substitutes,
                       Arg& arg) {
    if constexpr (is_tapa_stream<std::decay_t<Arg>>::value) {
      const auto plio = plios.find(index);
      if (plio != plios.end()) {
        auto substitute = stream_factory::named(arg, plio->second);
        substitutes.push_back(substitute);
        return *substitute;
      }
    }
    return arg;
  }

  // The invoke as a hybrid run records it: the task applied to its
  // accessed arguments, and the streams those arguments touch.
  template <size_t... Is, typename... CapturedArgs>
  static recorded_invoke recorded(InvokeMode mode, F&& func,
                                  std::index_sequence<Is...>,
                                  CapturedArgs&&... args) {
    // Braced initialization evaluates the accessors left to right.
    std::tuple<std::decay_t<std::tuple_element_t<Is, Params>>...> values{
        accessor<std::tuple_element_t<Is, Params>, CapturedArgs>::access(
            std::forward<CapturedArgs>(args))...};
    recorded_invoke invoke;
    invoke.detach = mode == InvokeMode::kDetach;
    (record_streams(std::get<Is>(values), invoke.uses), ...);
    (memory_uses<std::decay_t<std::tuple_element_t<Is, Params>>>::collect(
         Is, std::get<Is>(values), invoke.memories),
     ...);
    invoke.functor = [func = FuncType(func), values]() mutable {
      std::apply(func, values);
    };
    return invoke;
  }

  // Which task an invoke makes, to number the parent's invokes of it.
  static const void* task_key(F& f) {
    if constexpr (std::is_pointer<FuncType>::value) {
      return reinterpret_cast<const void*>(static_cast<FuncType>(f));
    } else {
      return static_cast<const void*>(&f);
    }
  }

  template <typename Func, size_t... Is, typename... CapturedArgs>
  static auto functor_with_accessors(const invoke_slot& slot, Func&& func,
                                     std::index_sequence<Is...>,
                                     CapturedArgs&&... args) {
    // Each accessor knows which parameter it binds, for the async_mmap it
    // may build (see `binding_log_prefix`).
    struct binding {
      ~binding() { set_binding(nullptr, 0); }
    } const unbind;
    // Braced initialization evaluates the accessors left to right.
    std::tuple<std::decay_t<std::tuple_element_t<Is, Params>>...> values{
        (set_binding(&slot, static_cast<int>(Is)),
         accessor<std::tuple_element_t<Is, Params>, CapturedArgs>::access(
             std::forward<CapturedArgs>(args)))...};
    return
        [func = FuncType(func), values]() mutable { std::apply(func, values); };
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

  template <typename Func, typename... Args>
  task& invoke(Func&& func, Args&&... args) {
    return invoke<join>(std::forward<Func>(func), "",
                        std::forward<Args>(args)...);
  }

  template <internal::InvokeMode mode, typename Func, typename... Args>
  task& invoke(Func&& func, Args&&... args) {
    return invoke<mode>(std::forward<Func>(func), "",
                        std::forward<Args>(args)...);
  }

  template <typename Func, typename... Args, size_t name_size>
  task& invoke(Func&& func, const char (&name)[name_size], Args&&... args) {
    return invoke<join>(std::forward<Func>(func), name,
                        std::forward<Args>(args)...);
  }

  template <internal::InvokeMode mode, typename Func, typename... Args,
            size_t name_size>
  task& invoke(Func&& func, const char (&name)[name_size], Args&&... args) {
    return invoke_as<mode>(name, std::forward<Func>(func),
                           std::forward<Args>(args)...);
  }

  /// Host-only invoke with @c executable to override execution target.
  /// Must be called before any direct @c tapa::stream reader/writer.
  template <typename Func, typename... Args>
  task& invoke(Func&& func, executable exe, Args&&... args) {
    if (exe.path_.empty()) {
      return invoke(std::forward<Func>(func), std::forward<Args>(args)...);
    }

    auto instance = std::make_shared<internal::frt::Instance>(exe.path_);
    internal::invoker<Func>::set_fpga_args(*instance, /*streams=*/nullptr,
                                           std::index_sequence_for<Args...>{},
                                           std::forward<Args>(args)...);
    return invoke_frt(std::move(instance));
  }

  template <internal::InvokeMode mode, int n, typename Func, typename... Args>
  task& invoke(Func&& func, Args&&... args) {
    return invoke<mode, n>(std::forward<Func>(func), "",
                           std::forward<Args>(args)...);
  }

  template <internal::InvokeMode mode, int n, typename Func, typename... Args,
            size_t name_size>
  task& invoke(Func&& func, const char (&name)[name_size], Args&&... args) {
    for (int i = 0; i < n; ++i) {
      // Forwarding inside the loop is load-bearing: accessor<T, seq> only
      // matches rvalue `seq&&` and increments the shared position counter on
      // each replica; the accessors never move from the forwarded arguments.
      // A named invoke's instance i is `<name>_<i>`, as in the RTL.
      invoke_as<mode>(
          name_size > 1 ? std::string(name) + "_" + std::to_string(i) : "",
          std::forward<Func>(func), std::forward<Args>(args)...);
    }
    return *this;
  }

 private:
  template <internal::InvokeMode mode, typename Func, typename... Args>
  task& invoke_as(const std::string& name, Func&& func, Args&&... args) {
    static_assert(
        internal::is_callable_v<typename std::remove_reference_t<Func>>,
        "the first argument for tapa::task::invoke() must be callable");
    internal::invoker<Func>::template invoke<Args...>(
        mode, function_, name, std::forward<Func>(func),
        std::forward<Args>(args)...);
    return *this;
  }

  task& invoke_frt(std::shared_ptr<internal::frt::Instance> instance);

  const char* function_;
};

}  // namespace tapa
