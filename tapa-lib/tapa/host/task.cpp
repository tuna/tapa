// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#include "tapa/host/tapa.h"

#include <chrono>
#include <csignal>
#include <cstdlib>

#include <algorithm>
#include <atomic>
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
#include <unordered_map>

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

// Instances handed to `schedule_frt_instance` that have not finished yet,
// and how many have finished. Both are needed to tell "no instance has
// started" (nothing to wait for yet) from "every instance is done" (a
// blocked FRT-bound stream will never be served).
std::atomic<int> frt_instances_in_flight{0};
std::atomic<int> frt_instances_finished{0};

}  // namespace

void note_frt_instance_scheduled() {
  frt_instances_in_flight.fetch_add(1, std::memory_order_relaxed);
}

void note_frt_instance_finished() {
  frt_instances_finished.fetch_add(1, std::memory_order_relaxed);
  frt_instances_in_flight.fetch_sub(1, std::memory_order_relaxed);
}

bool every_frt_instance_finished() {
  return frt_instances_finished.load(std::memory_order_relaxed) > 0 &&
         frt_instances_in_flight.load(std::memory_order_relaxed) == 0;
}

int frt_instances_scheduled() {
  // Scheduling adds one in flight; finishing moves one across. The sum is
  // therefore the running total and never decreases.
  return frt_instances_finished.load(std::memory_order_relaxed) +
         frt_instances_in_flight.load(std::memory_order_relaxed);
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

// A stream name as a kernel argument spells it: a channel `a[2]` of a
// stream array is the argument `a_2`.
std::string KernelArgName(const std::string& name) {
  std::string out;
  for (char c : name) {
    if (c == '[') {
      out += '_';
    } else if (c != ']') {
      out += c;
    }
  }
  return out;
}

// The software call that binds the kernel stream and its use of that stream.
std::pair<size_t, const stream_use*> find_binding(
    const std::vector<recorded_invoke>& invokes, const std::string& name) {
  for (size_t i = 0; i < invokes.size(); ++i) {
    for (const stream_use& use : invokes[i].uses) {
      if (KernelArgName(use.name) == name) return {i, &use};
    }
  }
  LOG(FATAL) << "kernel stream '" << name << "' connects to no task; the "
             << "host binds each stream by its name, so name it after its "
             << "variable, e.g. tapa::stream<T> a_q(\"a_q\"); a stream an "
             << "inlined instance declares is named <instance>_<variable>";
  return {0, nullptr};
}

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
                    memory_side side, std::vector<recorded_invoke>& added) {
  std::vector<std::function<void()>> returned;
  for (const auto& port : ports) {
    auto use = std::find_if(
        invoke.memories.begin(), invoke.memories.end(),
        [&](const memory_use& use) { return use.param == port.param; });
    LOG_IF(FATAL, use == invoke.memories.end() || !use->cross || !use->serve)
        << "the compiler expects AI Engine async_mmap parameter " << port.param
        << " here; rebuild the kernel from this source";
    returned.push_back(use->cross(port, side, added));
    use->serve = nullptr;
  }
  if (!returned.empty() && side != memory_side::kMemory) {
    invoke.functor = [functor = std::move(invoke.functor),
                      returned = std::move(returned)] {
      functor();
      for (const auto& done : returned) done();
    };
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
            const std::unordered_map<std::string, frt::HostStream>& ports,
            const std::vector<frt::HostStream>& top_ports,
            const std::map<int, stream_use>& top_streams,
            const std::vector<recorded_invoke>& invokes) {
  auto closes = std::make_shared<std::vector<std::function<void()>>>();
  for (const auto& [name, port] : ports) {
    auto [path, close] =
        find_binding(invokes, name).second->copy(/*reads=*/false);
    instance.SetStreamArg(port.index, path);
    closes->push_back(std::move(close));
  }
  // The graph's input is what software simulation takes from the host's
  // stream, which may hold more; its output, what software pushes there.
  for (const frt::HostStream& port : top_ports) {
    const auto stream = top_streams.find(port.index);
    LOG_IF(FATAL, stream == top_streams.end())
        << "the kernel's argument " << port.index << " ('" << port.name
        << "') is a stream, but the host binds no stream there";
    auto [path, close] = stream->second.copy(/*reads=*/port.kernel_reads);
    instance.SetStreamArg(port.index, path);
    closes->push_back(std::move(close));
  }
  const auto close_all = [closes] {
    for (const std::function<void()>& close : *closes) close();
  };
  auto joined = std::make_shared<std::atomic<size_t>>(0);
  for (const recorded_invoke& invoke : invokes) {
    if (!invoke.detach) joined->fetch_add(1);
  }

  LOG(INFO) << "AI Engine simulation: the design runs in software, then the "
            << "simulator replays its " << ports.size() + top_ports.size()
            << " stream(s)";
  instance.WriteToDevice();
  instance.Exec();
  if (joined->load() == 0) close_all();
  task scope;
  for (const recorded_invoke& invoke : invokes) {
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
  const auto side = replaying ? memory_side::kBoth
                    : live    ? memory_side::kMemory
                              : memory_side::kTask;
  std::vector<recorded_invoke> pending, software, added;
  pending.push_back({false, body, {}, {}});
  for (const auto& task : tasks) {
    CHECK(!pending.empty())
        << "extra call in the compiler host plan; rebuild the kernel";
    auto invoke = std::move(pending.back());
    pending.pop_back();
    if (task.kind != FrtTaskKind::Inline) {
      const bool on_aie = task.kind == FrtTaskKind::Aie;
      if (on_aie) cross_memories(invoke, task.memories, side, added);
      if (replaying || on_aie != live) software.push_back(std::move(invoke));
      continue;
    }

    auto children = record_body(invoke.functor);
    CHECK_EQ(children.size(), task.invokes)
        << "wrong call count in " << (task.name.empty() ? "the top" : task.name)
        << "; rebuild the kernel from this source";
    if (!task.name.empty()) {
      // Forwarded streams keep their names. Local ones take the instance
      // prefix used by tapa-ir's scoped_name.
      std::unordered_map<const void*, std::string_view> outer;
      for (const auto& use : invoke.uses) outer.emplace(use.queue, use.name);
      for (auto& child : children) {
        for (auto& use : child.uses) {
          const auto known = outer.find(use.queue);
          if (known == outer.end())
            use.name = task.name + "_" + use.name;
          else
            use.name = known->second;
        }
      }
    }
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
  std::unordered_map<std::string, frt::HostStream> ports;
  std::vector<frt::HostStream> top_ports;
  for (const frt::HostStream& stream : instance.HostStreams()) {
    if (stream.index >= bound_args) {
      ports.emplace(stream.name, stream);
    } else {
      top_ports.push_back(stream);
    }
  }
  const frt::AieSimulation aie = instance.SimulatesAie();
  const bool replaying = aie == frt::AieSimulation::kReplay;
  if (ports.empty() && (top_ports.empty() || !replaying)) return false;

  const auto invokes = record_invokes(top_body, instance.HostTasks(), aie);
  if (replaying) {
    for (const auto& invoke : invokes) serve_memories(invoke);
    replay(instance, ports, top_ports, top_streams, invokes);
    return true;
  }

  const bool aie_device = aie == frt::AieSimulation::kLive;
  // An AI Engine simulator learns that an input is complete when its
  // software producer returns and the host closes it.
  std::vector<std::vector<std::function<void()>>> closes(invokes.size());

  auto kernel_done = std::make_shared<std::atomic<bool>>(false);
  std::vector<std::function<void()>> forwards;
  for (const auto& [name, port] : ports) {
    // A ring's frame count goes with its frames, below.
    if (port.ring && port.ring->count) continue;
    const auto [producer, bound] = find_binding(invokes, name);
    CHECK_NE(bound->task_reads, port.kernel_reads)
        << "software and kernel disagree on the direction of stream '" << name
        << "'; rebuild the kernel from this source";
    if (port.kernel_reads && port.ring) {
      // The frames software releases on an AI Engine top's output ring,
      // counted, then their count once the writer returns, which the AI
      // Engine kernel sends on its own (see `HostStream::ring`).
      const auto ring = port.ring->arg;
      const auto count =
          std::find_if(ports.begin(), ports.end(), [ring](const auto& other) {
            const auto& peer = other.second.ring;
            return peer && peer->count && peer->arg == ring;
          });
      LOG_IF(FATAL, count == ports.end())
          << "the ring of the kernel's argument " << ring
          << " has no frame-count stream";
      auto counts = std::make_shared<frt_queue<elem_t<uint32_t>>>(
          2, count->first + ".count");
      instance.SetStreamArg(count->second.index,
                            counts->get_frt_stream().path());
      auto written = std::make_shared<std::atomic<bool>>(false);
      closes[producer].push_back(
          [written] { written->store(true, std::memory_order_release); });
      forwards.emplace_back();
      instance.SetStreamArg(
          port.index,
          bound->forwarded_path(
              forwards.back(),
              [written] { return written->load(std::memory_order_acquire); },
              [counts, frame = port.ring->frame](uint64_t moved) {
                counts->push({static_cast<uint32_t>(moved / frame), false});
              }));
      continue;
    }
    if (port.kernel_reads) {
      instance.SetStreamArg(port.index, bound->frt_path());
      if (aie_device) closes[producer].push_back(bound->close);
    } else {
      forwards.emplace_back();
      instance.SetStreamArg(
          port.index, bound->forwarded_path(forwards.back(),
                                            [kernel_done] {
                                              return kernel_done->load(
                                                  std::memory_order_acquire);
                                            },
                                            {}));
    }
  }

  if (aie_device) {
    LOG(INFO) << "AI Engine simulation: " << invokes.size()
              << " PL task(s) run in "
              << "software against the simulator's " << ports.size()
              << " PLIO stream(s)";
  } else {
    LOG(INFO) << "hybrid cosimulation: " << invokes.size()
              << " AI Engine task(s) run "
              << "in software against the kernel's " << ports.size()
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
  schedule_frt_instance(&instance, [kernel_done] {
    kernel_done->store(true, std::memory_order_release);
  });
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
#include <condition_variable>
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

std::deque<std::thread>* threads = nullptr;
const task* top_task = nullptr;
std::atomic<int> active_task_count{0};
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
    std::thread(run).detach();
  } else {
    threads->emplace_back(run);
  }
}

// Only the coroutine scheduler has a SIGINT cleanup flow.
void schedule_cleanup(const std::function<void()>&) {}

}  // namespace internal

task::task(const char* function) : function_(function) {
  std::unique_lock<std::mutex> lock(internal::mtx);
  ++internal::active_task_count;
  // Only the invoke's own thread starts one: a detached task outliving an
  // invoke would otherwise become the next invoke's top, which then waits
  // on nothing.
  if (internal::top_task == nullptr && internal::thread_invoke == 0) {
    internal::top_task = this;
    ++internal::invokes_begun;
    internal::reset_root_instance();
  }
  if (internal::threads == nullptr) {
    internal::threads = new std::deque<std::thread>;
  }
}

task::~task() {
  if (this == internal::top_task) {
    for (;;) {
      std::thread t;
      {
        std::unique_lock<std::mutex> lock(internal::mtx, std::defer_lock);
        if (internal::active_task_count == 1 && lock.try_lock()) {
          if (internal::threads->empty()) {
            break;
          }
          t = std::move(internal::threads->front());
          internal::threads->pop_front();
        }
      }
      if (t.joinable()) {
        // Joining is progress: back off only while no task can be joined.
        t.join();
        internal::blocked_poll_streak = 0;
      } else {
        reschedule_this_thread();
      }
    }
    std::unique_lock<std::mutex> lock(internal::mtx);
    internal::invokes_ended.store(internal::invokes_begun,
                                  std::memory_order_release);
    internal::top_task = nullptr;
  }
  std::unique_lock<std::mutex> lock(internal::mtx);
  --internal::active_task_count;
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

task& task::invoke_frt(std::shared_ptr<internal::frt::Instance> instance) {
  internal::schedule_frt_instance(std::move(instance));
  return *this;
}

}  // namespace tapa
