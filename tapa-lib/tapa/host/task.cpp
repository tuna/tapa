// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#include "tapa/host/tapa.h"

#include <chrono>
#include <csignal>
#include <cstdlib>

#include <algorithm>
#include <atomic>
#include <condition_variable>
#include <deque>
#include <exception>
#include <functional>
#include <iterator>
#include <list>
#include <map>
#include <memory>
#include <mutex>
#include <new>
#include <queue>
#include <string>
#include <string_view>
#include <thread>
#include <tuple>
#include <unordered_map>
#include <utility>

#include <sys/mman.h>
#include <time.h>

#include "tapa/host/frt/instance.h"
#include "tapa/host/private_util.h"

namespace tapa {

namespace internal {

thread_local int blocked_poll_streak = 0;
thread_local uint64_t blocked_poll_count = 0;

namespace {

// A running task instance: where it sits, for the names of its stream logs
// (see `instance_path`), and the invokes it has made so far.
struct instance {
  // Whether it descends from a detached invoke. Hardware waits on no
  // instance under a detached one, joined or not: the tasks a detached
  // upper task invokes are detached with it.
  bool detached = false;
  invoke_slot slot;
  // Its path once known: its slot names it, or its body's function does.
  std::string path;
  bool resolved = false;
  int invokes = 0;
  std::map<const void*, int> task_invokes;
};

// The top-level task's body, which runs outside any scheduled task and
// whose path is empty; reset when an invoke starts.
instance root_instance;
// The instance whose body this thread (or coroutine) runs, null in the
// top-level task's.
thread_local instance* current_instance = nullptr;

instance& running_instance() {
  return current_instance != nullptr ? *current_instance : root_instance;
}

// `f` as `schedule` runs it, as the instance of `slot`, or as part of the
// running instance without one; detached if `detach`.
std::function<void()> scoped(bool detach, const std::function<void()>& f,
                             const invoke_slot* slot) {
  auto self = std::make_shared<instance>();
  self->detached = detach;
  if (slot != nullptr) {
    self->slot = *slot;
  } else {
    self->path = running_instance().path;
    self->resolved = true;
  }
  return [self, f] {
    current_instance = self.get();
    f();
  };
}

// The invoke and parameter binding their arguments now (see
// `binding_log_prefix`).
thread_local const invoke_slot* binding_slot = nullptr;
thread_local int binding_param = 0;

}  // namespace

std::string join_path(const std::string& parent, const std::string& child) {
  return parent.empty() ? child : parent + "." + child;
}

std::string instance_path(const char* function) {
  instance& self = running_instance();
  if (&self == &root_instance) return "";
  if (!self.resolved) {
    self.path = join_path(self.slot.parent,
                          !self.slot.name.empty()
                              ? self.slot.name
                              : std::string(function) + "_" +
                                    std::to_string(self.slot.task_index));
    self.resolved = true;
  }
  return self.path;
}

invoke_slot next_invoke_slot(const char* invoker, const void* task,
                             const std::string& name) {
  instance& self = running_instance();
  invoke_slot slot;
  slot.parent = instance_path(invoker);
  slot.name = name;
  slot.index = self.invokes++;
  slot.task_index = self.task_invokes[task]++;
  return slot;
}

void reset_root_instance() { root_instance = instance(); }

void set_binding(const invoke_slot* slot, int param) {
  binding_slot = slot;
  binding_param = param;
}

std::string binding_log_prefix() {
  if (binding_slot == nullptr) return "";
  return join_path(
      join_path(binding_slot->parent, binding_slot->name.empty()
                                          ? std::to_string(binding_slot->index)
                                          : binding_slot->name),
      std::to_string(binding_param));
}

}  // namespace internal

namespace {

// Back off a thread that cannot proceed yet.
//
// A blocked channel usually clears within microseconds, so sleeping a flat
// millisecond put a 1 kHz ceiling on every blocked transfer — without
// coroutines (the macOS default) that ceiling *is* the simulation's runtime.
// Hand the CPU over first, and only start sleeping once this thread has
// failed often enough to look genuinely stalled, so an idle worker or a wait
// on hardware still parks rather than spinning. `note_poll_progress` resets
// the streak, so an alternating producer/consumer stays on the cheap path.
void reschedule_this_thread() {
  constexpr int kYieldRounds = 64;
  constexpr int kShortSleepRounds = 256;

  // Capped at the slowest rung: every streak past it already sleeps 1 ms,
  // and an unbounded increment is signed-overflow UB after ~25 days.
  const int streak = internal::blocked_poll_streak;
  if (streak < kYieldRounds + kShortSleepRounds) {
    ++internal::blocked_poll_streak;
  }
  if (streak < kYieldRounds) {
    std::this_thread::yield();
  } else if (streak < kYieldRounds + kShortSleepRounds) {
    std::this_thread::sleep_for(std::chrono::microseconds(20));
  } else {
    std::this_thread::sleep_for(std::chrono::milliseconds(1));
  }
}

}  // namespace

namespace internal {

namespace {

std::atomic<int> frt_instances_in_flight{0};

}  // namespace

void note_frt_instance_scheduled() {
  frt_instances_in_flight.fetch_add(1, std::memory_order_relaxed);
}

void note_frt_instance_finished() {
  frt_instances_in_flight.fetch_sub(1, std::memory_order_relaxed);
}

uint64_t parse_stall_warn_seconds(const char* text) {
  // Ten seconds sits far below the multi-hour hangs this exists to catch and
  // far above any legitimate gap between two stream operations in software
  // simulation, where a blocked channel normally clears in microseconds.
  constexpr double kDefaultSeconds = 10.;

  double seconds = kDefaultSeconds;
  if (text != nullptr && *text != '\0') {
    char* end = nullptr;
    const double parsed = std::strtod(text, &end);
    // UINT64_MAX nanoseconds; also rejects inf and NaN, whose conversion to
    // uint64_t is undefined behavior.
    constexpr double kMaxSeconds = static_cast<double>(UINT64_MAX) / 1e9;
    if (end != text && *end == '\0' && parsed >= 0. && parsed <= kMaxSeconds) {
      seconds = parsed;
    } else {
      LOG(WARNING) << "ignoring TAPA_STALL_WARN_SECONDS='" << text
                   << "'; expected a nonnegative number of seconds"
                   << " (at most " << kMaxSeconds << ")";
    }
  }
  return static_cast<uint64_t>(seconds * 1e9);
}

namespace {

// Blocked polls between clock reads. A deadlocked task polls in a tight
// scheduler loop, so this is reached in well under a second while keeping
// `clock_gettime` off all but a sliver of the blocked path.
constexpr uint64_t kStallSampleInterval = 512;

// A deadlock blocks every task at once, and one line per stuck channel is the
// useful part; past that it is repetition.
constexpr int kMaxStallWarnings = 8;

std::atomic<int> stall_warnings_emitted{0};

uint64_t stall_warn_threshold_ns() {
  static const uint64_t threshold =
      parse_stall_warn_seconds(std::getenv("TAPA_STALL_WARN_SECONDS"));
  return threshold;
}

uint64_t monotonic_ns() {
  return static_cast<uint64_t>(
      std::chrono::duration_cast<std::chrono::nanoseconds>(
          std::chrono::steady_clock::now().time_since_epoch())
          .count());
}

}  // namespace

void note_blocked_poll(const std::string& channel_name, const char* state) {
  const uint64_t threshold_ns = stall_warn_threshold_ns();
  if (threshold_ns == 0) return;

  // Zeroed by `note_poll_progress`, so this only climbs while nothing this
  // thread polls is clearing.
  const uint64_t polls = ++blocked_poll_count;
  if (polls % kStallSampleInterval != 0) return;

  thread_local uint64_t stall_since_ns = 0;
  thread_local bool warned = false;
  if (polls == kStallSampleInterval) {
    // First sample of this stall: start the clock rather than measure from a
    // previous one. Also re-arms the warning after progress resumed.
    stall_since_ns = monotonic_ns();
    warned = false;
    return;
  }
  if (warned) return;

  // A kernel instance may legitimately run for hours, and a host stream bound
  // to one is waiting on hardware or RTL rather than on a deadlocked peer.
  if (frt_instances_in_flight.load(std::memory_order_relaxed) > 0) return;

  const uint64_t elapsed_ns = monotonic_ns() - stall_since_ns;
  if (elapsed_ns < threshold_ns) return;
  warned = true;

  const int emitted =
      stall_warnings_emitted.fetch_add(1, std::memory_order_relaxed);
  if (emitted >= kMaxStallWarnings) return;
  LOG(WARNING) << "no stream progress for " << elapsed_ns / 1000000000
               << "s; blocked on channel '" << channel_name << "' (" << state
               << "). A consumer stuck on an empty channel or a producer stuck "
                  "on a full one usually means the two disagree on how many "
                  "elements the transaction carries. Set "
                  "TAPA_STALL_WARN_SECONDS to change the threshold, or 0 to "
                  "silence this.";
  if (emitted + 1 == kMaxStallWarnings) {
    LOG(WARNING) << "further channel stall warnings suppressed";
  }
}

namespace {

thread_local std::vector<recorded_invoke>* recording = nullptr;

std::vector<recorded_invoke> record_body(const std::function<void()>& body) {
  std::vector<recorded_invoke> invokes;
  struct restore {
    std::vector<recorded_invoke>* outer;
    ~restore() { recording = outer; }
  } const guard{recording};
  recording = &invokes;
  body();
  return invokes;
}

// An AI Engine call owns its memory crossings. Live simulation runs
// only the movers, hybrid cosimulation only the bridges. Replay runs both.
void cross_memories(recorded_invoke& invoke,
                    const std::vector<frt::MemoryCrossing>& ports,
                    frt::AieSimulation mode,
                    std::vector<recorded_invoke>& added) {
  if (ports.empty()) return;
  // All bridges of a task see the same return, irrespective of the number
  // of ports or the directions used on each port.
  std::function<bool()> returned;
  if (mode != frt::AieSimulation::kLive) {
    auto done = std::make_shared<std::atomic<bool>>(false);
    returned = [done] { return done->load(std::memory_order_acquire); };
    invoke.functor = [functor = std::move(invoke.functor), done] {
      functor();
      done->store(true, std::memory_order_release);
    };
  }
  for (const auto& port : ports) {
    auto use = std::find_if(
        invoke.memories.begin(), invoke.memories.end(),
        [&](const memory_use& use) { return use.param == port.param; });
    LOG_IF(FATAL, use == invoke.memories.end() || !use->cross || !use->serve)
        << "the compiler expects AI Engine async_mmap parameter " << port.param
        << " here; rebuild the kernel from this source";
    use->cross(port, mode != frt::AieSimulation::kNone, returned, added);
    use->serve = nullptr;
  }
}

// Serves from host memory every async_mmap of `invoke` that no AI Engine
// port takes over (see `cross_memories`).
void serve_memories(const recorded_invoke& invoke) {
  for (const memory_use& use : invoke.memories) {
    if (use.serve) use.serve();
  }
}

// An AI Engine simulator that replays: every invoke runs in software, each
// kernel stream gets a copy of what is pushed on it, and the copies close
// once every joined invoke has returned. The instance takes the copies
// from the moment it runs, so it runs before any task.
void replay(frt::Instance& instance,
            const std::vector<recorded_invoke>& invokes,
            std::vector<type_erased_queue::Queue> copies) {
  auto streams = std::make_shared<decltype(copies)>(std::move(copies));
  const auto close_all = [streams] {
    for (const auto& stream : *streams) stream->close();
  };
  auto joined = std::make_shared<std::atomic<size_t>>(0);
  for (const recorded_invoke& invoke : invokes) {
    if (!invoke.detach) joined->fetch_add(1);
  }

  LOG(INFO) << "AI Engine simulation: the design runs in software, then the "
            << "simulator replays its " << streams->size() << " stream(s)";
  instance.WriteToDevice();
  instance.Exec();
  if (joined->load() == 0) close_all();
  task scope;
  for (const recorded_invoke& invoke : invokes) {
    serve_memories(invoke);
    if (invoke.detach) {
      schedule(/*detach=*/true, invoke.functor);
      continue;
    }
    schedule(/*detach=*/false, [functor = invoke.functor, joined, close_all] {
      functor();
      if (joined->fetch_sub(1) == 1) close_all();
    });
  }
  schedule(/*detach=*/false, [&instance] {
    while (!instance.IsFinished()) yield("the AI Engine simulator is running");
    instance.ReadFromDevice();
    instance.Finish();
  });
}

// Only a call-count diagnostic needs the full path. Walk backward over
// complete sibling subtrees to find each enclosing body.
std::string scope_name(const frt::HostTask* top, const frt::HostTask* task) {
  if (task == top) return "the top";
  std::deque<std::string_view> path{task->name};
  size_t siblings = 0;
  while (--task != top) {
    if (task->invokes <= siblings) {
      siblings = siblings - task->invokes + 1;
    } else {
      path.push_front(task->name);
      siblings = 0;
    }
  }
  std::string name;
  for (auto part : path) {
    if (!name.empty()) name += '_';
    name += part;
  }
  return name;
}

}  // namespace

std::vector<recorded_invoke>* current_recording() { return recording; }

std::vector<recorded_invoke> record_invokes(
    const std::function<void()>& body, const std::vector<frt::HostTask>& tasks,
    frt::AieSimulation aie) {
  CHECK(!tasks.empty() && tasks.front().kind == FrtTaskKind::Inline &&
        tasks.front().name.empty())
      << "hybrid execution requires a compiler host plan; rebuild the kernel "
         "with TAPA";
  const bool replaying = aie == frt::AieSimulation::kReplay;
  const bool live = aie == frt::AieSimulation::kLive;
  std::vector<recorded_invoke> pending, software, added;
  pending.push_back({false, body, {}, {}});
  for (const auto& task : tasks) {
    CHECK(!pending.empty())
        << "extra call in the compiler host plan; rebuild the kernel";
    auto invoke = std::move(pending.back());
    pending.pop_back();
    if (task.kind != FrtTaskKind::Inline) {
      CHECK_EQ(invoke.uses.size(), task.streams.size())
          << "wrong stream count in the compiler host plan; rebuild the kernel "
             "from this source";
      for (size_t i = 0; i < task.streams.size(); ++i) {
        invoke.uses[i].crossing = &task.streams[i];
      }
      const bool on_aie = task.kind == FrtTaskKind::Aie;
      if (on_aie) cross_memories(invoke, task.memories, aie, added);
      if (replaying || on_aie != live) software.push_back(std::move(invoke));
      continue;
    }

    auto children = record_body(invoke.functor);
    CHECK_EQ(children.size(), task.invokes)
        << "wrong call count in " << scope_name(tasks.data(), &task)
        << "; rebuild the kernel from this source";
    // Visit the first call next, leaving its siblings on the stack.
    std::move(children.rbegin(), children.rend(), std::back_inserter(pending));
  }
  CHECK(pending.empty()) << "incomplete compiler host plan; rebuild the kernel";
  std::move(added.begin(), added.end(), std::back_inserter(software));
  return software;
}

bool hybrid_run(frt::Instance& instance, int bound_args,
                const std::map<int, stream_use>& top_streams,
                const std::function<void()>& top_body) {
  const auto& ports = instance.HostStreams();
  const auto aie = instance.SimulatesAie();
  const bool replaying = aie == frt::AieSimulation::kReplay;
  const bool aie_device = aie == frt::AieSimulation::kLive;
  std::unordered_map<uint32_t, const frt::HostStream*> count_ports;
  size_t crossings = 0;
  for (const auto& port : ports) {
    if (port.index < bound_args) continue;
    ++crossings;
    if (port.ring && port.ring->count)
      count_ports.emplace(port.ring->arg, &port);
  }
  // Independent subgraphs still run on their assigned fabric even when
  // no channel crosses between them. A plain kernel has no host plan.
  const auto& tasks = instance.HostTasks();
  if (tasks.empty() && !crossings && aie == frt::AieSimulation::kNone) {
    return false;
  }
  const auto invokes = record_invokes(top_body, tasks, aie);
  // Both ends run during replay. Copy each crossing at its writer.
  std::unordered_map<std::string_view, std::pair<size_t, const stream_use*>>
      bindings;
  for (size_t i = 0; i < invokes.size(); ++i) {
    for (const auto& use : invokes[i].uses) {
      if (use.name().empty() || (replaying && use.task_reads)) continue;
      CHECK(bindings.emplace(use.name(), std::make_pair(i, &use)).second)
          << "multiple software bindings for kernel stream '" << use.name()
          << "'";
    }
  }
  // Live inputs close when their producers return. Replay copies all
  // close together once the last joined task returns.
  std::vector<std::vector<std::function<void()>>> closes(invokes.size());
  std::vector<std::function<void()>> forwards;
  std::vector<type_erased_queue::Queue> copies;
  for (const auto& port : ports) {
    if (port.ring && port.ring->count) continue;
    const auto& name = port.name;
    const bool top = port.index < bound_args;
    if (top && !replaying) continue;
    const stream_use* bound;
    size_t producer = 0;
    if (top) {
      const auto it = top_streams.find(port.index);
      CHECK(it != top_streams.end()) << "no host stream for argument "
                                     << port.index << " ('" << name << "')";
      bound = &it->second;
    } else {
      const auto it = bindings.find(name);
      CHECK(it != bindings.end())
          << "no software binding for kernel stream '" << name
          << "'; rebuild the kernel from this source";
      std::tie(producer, bound) = it->second;
      bindings.erase(it);
    }
    if (replaying) {
      // A top input may hold more than the design takes from the host.
      copies.push_back(bound->queue->copy(/*reads=*/top && port.kernel_reads));
      instance.SetStreamArg(port.index, copies.back());
      continue;
    }
    CHECK_NE(bound->task_reads, port.kernel_reads)
        << "software and kernel disagree on the direction of stream '" << name
        << "'; rebuild the kernel from this source";
    if (port.kernel_reads && port.ring) {
      // The frames software releases on an AI Engine top's output ring,
      // counted, then their count once the writer returns, which the AI
      // Engine kernel sends on its own (see `HostStream::ring`).
      const auto ring = port.ring->arg;
      const auto count = count_ports.find(ring);
      CHECK(count != count_ports.end()) << "the ring of the kernel's argument "
                                        << ring << " has no frame-count stream";
      auto counts = std::make_shared<frt_queue<uint32_t>>(
          2, count->second->name + ".count");
      instance.SetStreamArg(count->second->index, counts);
      closes[producer].push_back(
          [queue = bound->queue] { queue->mark_peer_done(); });
      forwards.emplace_back();
      instance.SetStreamArg(
          port.index,
          bound->queue->forward(
              bound->task_reads, forwards.back(),
              [counts, frame = port.ring->frame](uint64_t moved) {
                counts->push({static_cast<uint32_t>(moved / frame), false});
              }));
      continue;
    }
    if (port.kernel_reads) {
      instance.SetStreamArg(port.index, bound->queue);
      if (aie_device)
        closes[producer].push_back([queue = bound->queue] { queue->close(); });
    } else {
      forwards.emplace_back();
      instance.SetStreamArg(
          port.index,
          bound->queue->forward(bound->task_reads, forwards.back(), {}));
    }
  }

  CHECK(bindings.empty()) << "missing kernel stream '"
                          << bindings.begin()->first
                          << "'; rebuild the kernel from this source";
  if (replaying) {
    replay(instance, invokes, std::move(copies));
    return true;
  }
  if (aie_device) {
    LOG(INFO) << "AI Engine simulation: " << invokes.size()
              << " PL task(s) run in "
              << "software against the simulator's " << crossings
              << " PLIO stream(s)";
  } else {
    LOG(INFO) << "hybrid cosimulation: " << invokes.size()
              << " AI Engine task(s) run "
              << "in software against the kernel's " << crossings
              << " AI Engine stream(s)";
  }
  task scope;
  for (const std::function<void()>& forward : forwards) {
    schedule(/*detach=*/false, forward);
  }
  for (size_t i = 0; i < invokes.size(); ++i) {
    serve_memories(invokes[i]);
    if (closes[i].empty()) {
      schedule(invokes[i].detach, invokes[i].functor);
      continue;
    }
    schedule(invokes[i].detach,
             [functor = invokes[i].functor, closes = std::move(closes[i])] {
               functor();
               for (const std::function<void()>& close : closes) close();
             });
  }
  schedule_frt_instance(&instance);
  return true;
}

// Killed via SIGINT when tapa::invoke synchronous kernel is running.
frt::Instance* frt_sync_kernel_instance = nullptr;
extern "C" void kill_frt_sync_kernel(int) {
  if (frt_sync_kernel_instance) {
    frt_sync_kernel_instance->Kill();
    frt_sync_kernel_instance = nullptr;
  }
  exit(EXIT_FAILURE);
}

}  // namespace internal

}  // namespace tapa

#if TAPA_ENABLE_COROUTINE

#include <boost/coroutine2/coroutine.hpp>
#ifdef BOOST_USE_SEGMENTED_STACKS
#include <boost/coroutine2/segmented_stack.hpp>
using coroutine_stack = boost::coroutines2::segmented_stack;
#else
#include <boost/context/fixedsize_stack.hpp>
using coroutine_stack = boost::context::fixedsize_stack;
#endif
using std::condition_variable;
using std::mutex;

using std::function;
using std::string;

#ifdef BOOST_USE_SEGMENTED_STACKS
// libgcc's split-stack runtime keeps the page size in a static that only
// __morestack_load_mmap() fills in. It normally runs from an .init_array
// entry that rides in with libgcc's morestack.o, but nothing guarantees the
// linker pulls that member when no translation unit is compiled
// -fsplit-stack (Clang cannot). Left at zero, the page-size rounding in
// allocate_segment turns every request into mmap(length = 0), and each
// coroutine dies with "unable to allocate additional stack space: errno 22".
// Declared weak so a libgcc without the symbol still links.
extern "C" void __morestack_load_mmap(void) __attribute__((weak));
#endif

using pull_type = boost::coroutines2::coroutine<void>::pull_type;
using push_type = boost::coroutines2::coroutine<void>::push_type;
using std::unique_lock;

namespace tapa {

namespace internal {

namespace {

thread_local pull_type* current_handle = nullptr;
thread_local bool debug = false;
mutex debug_mtx;  // Serialize debug logging across threads.

}  // namespace

namespace {

void yield_to_scheduler() {
  if (current_handle == nullptr) {
    reschedule_this_thread();
  } else {
    // Each coroutine's stack keeps its own handle and instance while
    // this worker runs the other tasks.
    pull_type* const handle = current_handle;
    instance* const self = current_instance;
    (*handle)();
    current_handle = handle;
    current_instance = self;
  }
}

}  // namespace

void yield(const char* reason) {
  if (debug) {
    unique_lock l(debug_mtx);
    LOG(INFO) << reason;
  }
  yield_to_scheduler();
}

void yield(const string& channel_name, const char* state) {
  if (debug) {
    unique_lock l(debug_mtx);
    LOG(INFO) << "channel '" << channel_name << "' is " << state;
  }
  note_blocked_poll(channel_name, state);
  yield_to_scheduler();
}

namespace {

uint64_t get_time_ns() {
  timespec tp;
  clock_gettime(CLOCK_MONOTONIC, &tp);
  return static_cast<uint64_t>(tp.tv_sec) * 1000000000 + tp.tv_nsec;
}

// Idempotent: safe whether or not the .init_array entry already ran.
void ensure_split_stack_runtime_ready() {
#ifdef BOOST_USE_SEGMENTED_STACKS
  if (__morestack_load_mmap != nullptr) __morestack_load_mmap();
#endif
}

#include "tapa/host/private_scheduler.h"

thread_pool* pool = nullptr;
const task* top_task = nullptr;
mutex mtx;

// SIGINT flow: main thread receives -> each worker sets signal ->
// each worker consumes its signal and logs one round of blocked calls.
constexpr int64_t kSignalThreshold = 500 * 1000 * 1000;  // 500 ms
int64_t last_signal_timestamp = 0;
void signal_handler(int signal) {
  const int64_t signal_timestamp = get_time_ns();
  if (last_signal_timestamp != 0 &&
      signal_timestamp - last_signal_timestamp < kSignalThreshold) {
    LOG(INFO) << "caught SIGINT twice in " << kSignalThreshold / 1000000
              << " ms; exit";
    pool->run_cleanup_tasks();
    exit(EXIT_FAILURE);
  }
  LOG(INFO) << "caught SIGINT";
  last_signal_timestamp = signal_timestamp;
  pool->send(signal);
}

}  // namespace

void schedule(bool detach, const function<void()>& f, const invoke_slot* slot) {
  detach = detach || running_instance().detached;
  pool->add_task(detach, scoped(detach, f, slot));
}

void schedule_cleanup(const function<void()>& f) { pool->add_cleanup_task(f); }

}  // namespace internal

task::task(const char* function) : function_(function) {
  unique_lock lock(internal::mtx);
  if (internal::pool == nullptr) {
    internal::pool = new internal::thread_pool;
    internal::top_task = this;
    internal::reset_root_instance();
  }
}

task::~task() {
  if (this == internal::top_task) {
    internal::pool->wait();
    internal::pool->stop();
    unique_lock lock(internal::mtx);
    delete internal::pool;
    internal::pool = nullptr;
    internal::top_task = nullptr;
  }
}

}  // namespace tapa

// Weak definitions for asan compatibility with boost's ucontext.
extern "C" {
__attribute__((weak)) void __sanitizer_start_switch_fiber(void**, const void*,
                                                          size_t) {}
__attribute__((weak)) void __sanitizer_finish_switch_fiber(void*, const void**,
                                                           size_t*) {}
}

#else  // TAPA_ENABLE_COROUTINE

namespace tapa {
namespace internal {

namespace {

// Owned by the top task. A static deque would destroy joinable threads
// if the synchronous device handler exits with a simulation in flight.
std::deque<std::thread>* joined = nullptr;
const task* top_task = nullptr;
size_t host_scopes = 0;
std::condition_variable host_done;
std::mutex mtx;

// The invokes whose top task was constructed (under `mtx`), and those whose
// top task has returned. A task's thread serves the invoke it was scheduled
// under; once that invoke has ended, which only its detached tasks outlive,
// the thread ends at its next yield, unwinding as a coroutine does when the
// coroutine build deletes its pool.
uint64_t invokes_begun = 0;
std::atomic<uint64_t> invokes_ended{0};
thread_local uint64_t thread_invoke = 0;  // 0: not a task's thread

struct invoke_ended {};

void end_if_invoke_ended() {
  if (thread_invoke != 0 &&
      thread_invoke <= invokes_ended.load(std::memory_order_acquire) &&
      std::uncaught_exceptions() == 0) {
    throw invoke_ended{};
  }
}

}  // namespace

void yield(const char*) {
  end_if_invoke_ended();
  reschedule_this_thread();
}

void yield(const std::string& channel_name, const char* state) {
  end_if_invoke_ended();
  note_blocked_poll(channel_name, state);
  reschedule_this_thread();
}

void schedule(bool detach, const std::function<void()>& f,
              const invoke_slot* slot) {
  detach = detach || running_instance().detached;
  std::unique_lock<std::mutex> lock(internal::mtx);
  const uint64_t invoke = thread_invoke != 0 ? thread_invoke : invokes_begun;
  auto run = [invoke, f = scoped(detach, f, slot)] {
    thread_invoke = invoke;
    try {
      f();
    } catch (const invoke_ended&) {
    }
  };
  if (detach) {
    std::thread(std::move(run)).detach();
  } else {
    joined->emplace_back(std::move(run));
  }
}

// Only the coroutine scheduler has a SIGINT cleanup flow.
void schedule_cleanup(const std::function<void()>&) {}

}  // namespace internal

task::task(const char* function) : function_(function) {
  // A detached task may construct its own task after its invoke ends.
  // Only the host starts a new invoke.
  if (internal::thread_invoke != 0) return;
  std::lock_guard lock(internal::mtx);
  if (internal::top_task == nullptr) {
    internal::joined = new std::deque<std::thread>;
    internal::top_task = this;
    ++internal::invokes_begun;
    internal::reset_root_instance();
  }
  ++internal::host_scopes;
}

task::~task() {
  if (internal::thread_invoke != 0) return;
  std::unique_lock lock(internal::mtx);
  if (--internal::host_scopes == 0) internal::host_done.notify_one();
  if (this != internal::top_task) return;
  // A joined upper task enqueues all its children before it returns.
  // Release the lock while joining so it can do so. Only detached tasks
  // remain once the queue drains, and their children are detached too.
  auto& joined = *internal::joined;
  for (;;) {
    // Another host scope can still enqueue work while the lock is free.
    internal::host_done.wait(lock, [] { return internal::host_scopes == 0; });
    if (joined.empty()) break;
    auto thread = std::move(joined.front());
    joined.pop_front();
    lock.unlock();
    thread.join();
    internal::blocked_poll_streak = 0;
    lock.lock();
  }
  delete std::exchange(internal::joined, nullptr);
  internal::invokes_ended.store(internal::invokes_begun,
                                std::memory_order_release);
  internal::top_task = nullptr;
}

}  // namespace tapa

#endif  // TAPA_ENABLE_COROUTINE

namespace tapa {
namespace internal {

void* allocate(size_t length) {
  void* addr = ::mmap(nullptr, length, PROT_READ | PROT_WRITE,
                      MAP_SHARED | MAP_ANONYMOUS, /*fd=*/-1, /*offset=*/0);
  if (addr == MAP_FAILED) throw std::bad_alloc();
  return addr;
}
void deallocate(void* addr, size_t length) {
  if (::munmap(addr, length) != 0) throw std::bad_alloc();
}

}  // namespace internal

}  // namespace tapa
