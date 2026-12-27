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
#include <limits>
#include <list>
#include <map>
#include <memory>
#include <mutex>
#include <new>
#include <optional>
#include <queue>
#include <ratio>
#include <string>
#include <string_view>
#include <thread>
#include <unordered_map>
#include <utility>
#include <variant>
#include <vector>

#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#include "tapa/host/frt/instance.h"
#include "tapa/host/private_util.h"

namespace tapa {

namespace internal {

thread_local int blocked_poll_streak = 0;
thread_local uint64_t blocked_poll_count = 0;
thread_local bool task_cancelled = false;

namespace {

// A running task instance: where it sits, for the names of its stream logs
// (see `instance_path`), and the invokes it has made so far.
struct instance {
  // Whether it descends from a detached invoke. Hardware waits on no
  // instance under a detached one, joined or not: the tasks a detached
  // upper task invokes are detached with it.
  bool detached = false;
  int invokes = 0;
  // A child keeps its slot only until its body supplies the function name.
  std::variant<std::string, invoke_slot> location;
  std::map<const void*, int> task_invokes;
  std::function<void()> body;
};

// Host scopes share the top-level task. The scheduler lock protects its
// invoke counters. Its path stays empty even across scheduler restarts.
std::mutex mtx;
const task* top_task = nullptr;
size_t host_scopes = 0;
instance root_instance;
thread_local instance* current_instance = &root_instance;

// A suspended coroutine can unwind while its worker is between tasks.
bool on_host() { return current_instance == &root_instance && !task_cancelled; }

// The body and its identity move together to one worker. Once running, the
// instance stays in place even when its coroutine yields.
void run_instance(instance& task) {
  current_instance = &task;
  task.body();
}

void enqueue(instance&& task);

// Keep the active argument in the runtime even when its conversion runs
// in a different shared library from its caller.
thread_local std::pair<const invoke_slot*, int> binding;

// An unnamed invoke uses its ordinal while binding its arguments, then
// the callee's name and per-task ordinal once its body is running.
std::string slot_path(const invoke_slot& slot, const char* function = nullptr) {
  if (!slot.name.empty()) return join_path(slot.parent, slot.name);
  const auto index = std::to_string(function ? slot.task_index : slot.index);
  return join_path(slot.parent,
                   function ? std::string(function) + "_" + index : index);
}

}  // namespace

void submit(bool detach, std::function<void()> body, const invoke_slot* slot) {
  const auto& parent = *current_instance;
  instance self;
  self.detached = detach || parent.detached;
  if (slot) {
    self.location = *slot;
  } else if (const auto* path = std::get_if<std::string>(&parent.location)) {
    self.location = *path;
  }
  self.body = std::move(body);
  enqueue(std::move(self));
}

std::string join_path(const std::string& parent, const std::string& child) {
  return parent.empty() ? child : parent + "." + child;
}

std::string instance_path(const char* function) {
  auto& location = current_instance->location;
  if (const auto* slot = std::get_if<invoke_slot>(&location)) {
    location = slot_path(*slot, function);
  }
  return std::get<std::string>(location);
}

invoke_slot next_invoke_slot(const char* invoker, const void* task,
                             const std::string& name) {
  instance& self = *current_instance;
  invoke_slot slot{instance_path(invoker), name};
  std::unique_lock lock(mtx, std::defer_lock);
  if (&self == &root_instance) lock.lock();
  slot.index = self.invokes++;
  slot.task_index = self.task_invokes[task]++;
  return slot;
}

void reset_root_instance() {
  root_instance.invokes = 0;
  root_instance.task_invokes.clear();
}

binding_scope::binding_scope() : previous_(std::exchange(binding, {})) {}
binding_scope::~binding_scope() { binding = previous_; }

void set_binding(const invoke_slot* slot, int param) {
  binding = {slot, param};
}

std::string binding_log_prefix() {
  const auto [slot, param] = binding;
  return slot ? slot_path(*slot) + "." + std::to_string(param) : "";
}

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
  const int streak = blocked_poll_streak;
  if (streak < kYieldRounds + kShortSleepRounds) {
    ++blocked_poll_streak;
  }
  if (streak < kYieldRounds) {
    std::this_thread::yield();
  } else if (streak < kYieldRounds + kShortSleepRounds) {
    std::this_thread::sleep_for(std::chrono::microseconds(20));
  } else {
    std::this_thread::sleep_for(std::chrono::milliseconds(1));
  }
}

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
  constexpr uint64_t kDefaultNs = 10000000000ULL;
  if (!text || !*text) return kDefaultNs;

  char* end;
  const double seconds = std::strtod(text, &end);
  // UINT64_MAX rounds up to 2^64 as a double. Exclude that endpoint
  // before converting, along with NaN and infinities.
  constexpr double kLimitSeconds = 0x1p64 / 1e9;
  if (end != text && !*end && seconds >= 0 && seconds < kLimitSeconds)
    return static_cast<uint64_t>(seconds * 1e9);
  LOG(WARNING) << "ignoring TAPA_STALL_WARN_SECONDS='" << text
               << "'; expected a nonnegative number of seconds"
               << " (less than " << kLimitSeconds << ")";
  return kDefaultNs;
}

void note_blocked_poll(const std::string& channel_name, const char* state) {
  // The full threshold range needs unsigned elapsed nanoseconds.
  using Nanoseconds = std::chrono::duration<uint64_t, std::nano>;
  using Sample =
      std::chrono::time_point<std::chrono::steady_clock, Nanoseconds>;
  static const Nanoseconds threshold(
      parse_stall_warn_seconds(std::getenv("TAPA_STALL_WARN_SECONDS")));
  if (threshold == Nanoseconds::zero()) return;

  // A deadlocked task polls in a tight loop. Sample only a fraction of
  // blocked calls and stop reading the clock once the warnings run out.
  constexpr uint64_t kStallSampleInterval = 512;
  constexpr int kMaxWarnings = 8;
  static std::atomic<int> warnings{0};

  // Zeroed by `note_poll_progress`, so this only climbs while nothing this
  // thread polls is clearing.
  const uint64_t polls = ++blocked_poll_count;
  if (polls % kStallSampleInterval != 0) return;
  int emitted = warnings.load(std::memory_order_relaxed);
  if (emitted >= kMaxWarnings) return;

  thread_local std::optional<Sample> since;
  if (polls == kStallSampleInterval) {
    // The first sample after progress arms a new warning.
    since = Sample::clock::now();
    return;
  }

  // Once warned, wait for progress. A kernel instance may legitimately
  // run for hours while a host stream waits on hardware or RTL.
  if (!since || frt_instances_in_flight.load(std::memory_order_relaxed) > 0)
    return;
  const auto elapsed = Sample::clock::now() - *since;
  if (elapsed < threshold) return;
  since.reset();

  // More than one worker can reach the threshold in the same sample.
  while (!warnings.compare_exchange_weak(emitted, emitted + 1,
                                         std::memory_order_relaxed)) {
    if (emitted >= kMaxWarnings) return;
  }
  const auto seconds =
      std::chrono::duration_cast<std::chrono::seconds>(elapsed);
  LOG(WARNING) << "no stream progress for " << seconds.count()
               << "s; blocked on channel '" << channel_name << "' (" << state
               << "). A consumer stuck on an empty channel or a producer stuck "
                  "on a full one usually means the two disagree on how many "
                  "elements the transaction carries. Set "
                  "TAPA_STALL_WARN_SECONDS to change the threshold, or 0 to "
                  "silence this.";
  if (emitted + 1 == kMaxWarnings) {
    LOG(WARNING) << "further channel stall warnings suppressed";
  }
}

namespace {

thread_local std::vector<recorded_invoke>* recording = nullptr;

void record_body(const std::function<void()>& body,
                 std::vector<recorded_invoke>& pending) {
  struct restore {
    std::vector<recorded_invoke>* outer;
    ~restore() { recording = outer; }
  } const guard{std::exchange(recording, &pending)};
  body();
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
  const auto done = mode == frt::AieSimulation::kLive
                        ? nullptr
                        : std::make_shared<std::atomic<bool>>(false);
  if (done)
    invoke.on_return.push_back(
        [done] { done->store(true, std::memory_order_release); });
  for (const auto& port : ports) {
    const memory_crossing crossing{port, mode != frt::AieSimulation::kNone,
                                   done, added};
    if (!invoke.memories || !invoke.memories->bind(crossing)) {
      LOG(FATAL) << "the compiler expects AI Engine async_mmap parameter "
                 << port.param << " here; rebuild the kernel from this source";
    }
  }
}

// Every stream of the replaying simulator is bound to its copy.
void close_replay(frt::Instance& instance) {
  for (const auto& port : instance.HostStreams())
    instance.StreamArg(port)->close();
}

// Start memory servers beside their owner. During replay, only joined
// tasks count down after running their own completion actions.
void schedule_invoke(recorded_invoke& invoke, frt::Instance& instance,
                     const std::shared_ptr<std::atomic_size_t>& replay) {
  if (auto bindings = std::exchange(invoke.memories, nullptr))
    bindings->serve();
  auto joined = invoke.detach ? nullptr : replay;
  if (joined || !invoke.on_return.empty()) {
    invoke.functor = [run = std::move(invoke.functor),
                      actions = std::move(invoke.on_return),
                      joined = std::move(joined), &instance] {
      run();
      for (const auto& action : actions) action();
      if (joined && joined->fetch_sub(1) == 1) close_replay(instance);
    };
  }
  submit(invoke.detach, std::move(invoke.functor));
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

    const auto first = pending.size();
    record_body(invoke.functor, pending);
    CHECK_EQ(pending.size() - first, task.invokes)
        << "wrong call count in " << scope_name(tasks.data(), &task)
        << "; rebuild the kernel from this source";
    // Inlining bypasses submit(). Propagate detach to the new calls only
    // and put the first on top of the stack.
    if (invoke.detach)
      for (auto i = first; i < pending.size(); ++i) pending[i].detach = true;
    std::reverse(pending.begin() + first, pending.end());
  }
  CHECK(pending.empty()) << "incomplete compiler host plan; rebuild the kernel";
  software.reserve(software.size() + added.size());
  std::move(added.begin(), added.end(), std::back_inserter(software));
  return software;
}

void kernel_run::execute(int bound_args,
                         const std::function<void()>& top_body) {
  const auto& ports = instance.HostStreams();
  const auto aie = instance.SimulatesAie();
  const bool replaying = aie == frt::AieSimulation::kReplay;
  const bool aie_device = aie == frt::AieSimulation::kLive;
  std::unordered_map<uint32_t, const frt::HostStream*> count_ports;
  size_t crossings = 0;
  for (const auto& port : ports) {
    if (port.ring && !port.ring->count)
      data_ports.emplace(port.ring->arg, &port);
    if (port.index < bound_args) continue;
    ++crossings;
    if (port.ring && port.ring->count)
      count_ports.emplace(port.ring->arg, &port);
  }
  // Independent subgraphs still run on their assigned fabric even when
  // no channel crosses between them. A plain kernel has no host plan.
  const auto& tasks = instance.HostTasks();
  if (tasks.empty() && !crossings && aie == frt::AieSimulation::kNone) {
    instance.WriteToDevice();
    instance.Exec();
    instance.ReadFromDevice();
    instance.Finish();
    return;
  }
  // The device borrows the recorded bindings until the scheduler joins.
  // A nested task would leave that join to its caller.
  std::vector<type_erased_queue::Queue> originals;
  std::vector<recorded_invoke> invokes;
  task scope;
  {
    std::lock_guard lock(mtx);
    CHECK(top_task == &scope)
        << "hybrid tapa::invoke must run outside an active tapa::task";
  }
  invokes = record_invokes(top_body, tasks, aie);
  // Both ends run during replay. Copy each crossing at its writer.
  struct binding {
    recorded_invoke& owner;
    const stream_use& use;
  };
  std::unordered_map<std::string_view, binding> bindings;
  size_t joined = 0;
  for (auto& invoke : invokes) {
    if (!invoke.detach) ++joined;
    for (const auto& use : invoke.uses) {
      if (use.name().empty() || (replaying && use.task_reads)) continue;
      CHECK(bindings.emplace(use.name(), binding{invoke, use}).second)
          << "multiple software bindings for kernel stream '" << use.name()
          << "'";
    }
  }
  std::vector<std::function<void()>> forwards;
  for (const auto& port : ports) {
    if (port.ring && port.ring->count) continue;
    if (port.index < bound_args) {
      if (replaying) {
        // Keep the original alive while replay binds its copy. A top
        // input may hold more than the design takes from the host.
        originals.push_back(instance.StreamArg(port));
        instance.SetStreamArg(port.index,
                              originals.back()->copy(port.kernel_reads));
      }
      continue;
    }
    const auto& name = port.name;
    const auto entry = bindings.extract(name);
    CHECK(entry) << "no software binding for kernel stream '" << name
                 << "'; rebuild the kernel from this source";
    const auto& [owner, use] = entry.mapped();
    const auto& queue = use.queue;
    if (replaying) {
      instance.SetStreamArg(port.index, queue->copy(/*reads=*/false));
      continue;
    }
    CHECK_NE(use.task_reads, port.kernel_reads)
        << "software and kernel disagree on the direction of stream '" << name
        << "'; rebuild the kernel from this source";
    if (port.kernel_reads && !port.ring) {
      instance.SetStreamArg(port.index, queue);
      if (aie_device) owner.on_return.push_back([queue] { queue->close(); });
      continue;
    }
    output_ring ring{};
    if (port.kernel_reads) {
      const auto arg = port.ring->arg;
      const auto count = count_ports.find(arg);
      CHECK(count != count_ports.end()) << "the ring of the kernel's argument "
                                        << arg << " has no frame-count stream";
      ring.frame = port.ring->frame;
      ring.counts = std::make_shared<frt_queue<uint32_t>>(
          2, count->second->name + ".count");
      instance.SetStreamArg(count->second->index, ring.counts);
      owner.on_return.push_back([queue] { queue->mark_peer_done(); });
    }
    instance.SetStreamArg(
        port.index, queue->forward(forwards.emplace_back(), std::move(ring)));
  }

  CHECK(bindings.empty()) << "missing kernel stream '"
                          << bindings.begin()->first
                          << "'; rebuild the kernel from this source";
  std::shared_ptr<std::atomic_size_t> replay;
  if (replaying) {
    // Start draining every copy before a producer can run.
    replay = std::make_shared<std::atomic_size_t>(joined);
    LOG(INFO) << "AI Engine simulation: the design runs in software, then the "
              << "simulator replays its " << ports.size() << " stream(s)";
    instance.WriteToDevice();
    instance.Exec();
    if (!joined) close_replay(instance);
  } else if (aie_device) {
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
  for (auto& forward : forwards) submit(/*detach=*/false, std::move(forward));
  for (auto& invoke : invokes) schedule_invoke(invoke, instance, replay);
  if (replaying) {
    submit(/*detach=*/false, [&instance = instance] {
      while (!instance.IsFinished())
        yield("the AI Engine simulator is running");
      instance.ReadFromDevice();
      instance.Finish();
    });
  } else {
    schedule_frt_instance(&instance);
  }
}

// Only the synchronous kernel scope installs the handler and owns its device.
static frt::Instance* frt_sync_kernel_instance = nullptr;
extern "C" {
static void kill_frt_sync_kernel(int) {
  if (frt_sync_kernel_instance) {
    frt_sync_kernel_instance->Kill();
    frt_sync_kernel_instance = nullptr;
  }
  exit(EXIT_FAILURE);
}
}

synchronous_kernel::synchronous_kernel(const std::string& bitstream)
    : instance(bitstream) {
  CHECK(frt_sync_kernel_instance == nullptr)
      << "kernel instance already exists";
  frt_sync_kernel_instance = &instance;
  previous_sigint_ = signal(SIGINT, &kill_frt_sync_kernel);
  CHECK(previous_sigint_ != SIG_ERR) << "failed to install SIGINT handler";
}

synchronous_kernel::~synchronous_kernel() {
  signal(SIGINT, previous_sigint_);
  auto* instance_ = &instance;
  CHECK(frt_sync_kernel_instance == instance_) << "kernel instance mismatch";
  frt_sync_kernel_instance = nullptr;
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

namespace tapa {

namespace internal {

namespace {

thread_local pull_type* current_handle = nullptr;
thread_local bool debug = false;
std::mutex debug_mtx;  // Serialize debug logging across threads.

void yield_to_scheduler() {
  if (current_handle == nullptr) {
    reschedule_this_thread();
  } else {
    // Each coroutine's stack keeps its own handle and instance while
    // this worker runs the other tasks.
    pull_type* const handle = current_handle;
    instance* const self = current_instance;
    const binding_scope suspended;
    (*handle)();
    current_handle = handle;
    current_instance = self;
  }
}

}  // namespace

void yield(const char* reason) {
  if (debug) {
    std::lock_guard l(debug_mtx);
    LOG(INFO) << reason;
  }
  yield_to_scheduler();
}

void yield(const std::string& channel_name, const char* state) {
  if (debug) {
    std::lock_guard l(debug_mtx);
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

// Initialize libgcc before startup even without its .init_array entry.
int worker_count() {
#ifdef BOOST_USE_SEGMENTED_STACKS
  if (__morestack_load_mmap != nullptr) __morestack_load_mmap();
#endif
  return get_worker_count(std::getenv("TAPA_CONCURRENCY"));
}

void complete_joined_task();

#include "tapa/host/private_scheduler.h"

thread_pool* pool = nullptr;
void (*previous_sigint)(int);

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

void complete_joined_task() {
  std::lock_guard lock(mtx);
  if (--pool->joined == 0) pool->idle.notify_one();
}

void enqueue(instance&& task) {
  std::lock_guard lock(mtx);
  const bool join = !task.detached;
  pool->add_task(std::move(task));
  // Count only after enqueueing succeeds, before a worker can complete.
  if (join) ++pool->joined;
}

}  // namespace

void schedule_cleanup(const std::function<void()>& f) {
  pool->add_cleanup_task(f);
}

}  // namespace internal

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
    task_cancelled = true;
    throw invoke_ended{};
  }
}

void enqueue(instance&& task) {
  std::unique_lock<std::mutex> lock(internal::mtx);
  const uint64_t invoke = thread_invoke != 0 ? thread_invoke : invokes_begun;
  const bool detach = task.detached;
  auto run = [invoke, task = std::move(task)]() mutable {
    thread_invoke = invoke;
    try {
      run_instance(task);
    } catch (const invoke_ended&) {
    }
  };
  if (detach) {
    std::thread(std::move(run)).detach();
  } else {
    joined->emplace_back(std::move(run));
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

// Only the coroutine scheduler has a SIGINT cleanup flow.
void schedule_cleanup(const std::function<void()>&) {}

}  // namespace internal

}  // namespace tapa

#endif  // TAPA_ENABLE_COROUTINE

namespace tapa {

task::task(const char* function) : function_(function) {
  if (!internal::on_host()) return;
  std::lock_guard lock(internal::mtx);
  if (!internal::top_task) {
#if TAPA_ENABLE_COROUTINE
    internal::pool = new internal::thread_pool;
    // The handler requires a live pool. Building its workers can throw.
    internal::previous_sigint = signal(SIGINT, internal::signal_handler);
#else
    internal::joined = new std::deque<std::thread>;
    ++internal::invokes_begun;
#endif
    internal::top_task = this;
    internal::reset_root_instance();
  } else {
    CHECK_NE(internal::host_scopes, 0u)
        << "cannot submit while the first host task shuts down";
  }
  ++internal::host_scopes;
}

task::~task() {
  if (!internal::on_host()) return;
  std::unique_lock lock(internal::mtx);
  --internal::host_scopes;
  if (this != internal::top_task) return;
  CHECK_EQ(internal::host_scopes, 0u) << "keep the first host task alive until "
                                         "all other host scopes have ended";
#if TAPA_ENABLE_COROUTINE
  internal::pool->idle.wait(lock, [] { return internal::pool->joined == 0; });
  // Detached workers can still submit detached children during shutdown.
  lock.unlock();
  internal::pool->stop();
  lock.lock();
  signal(SIGINT, internal::previous_sigint);
  delete std::exchange(internal::pool, nullptr);
#else
  // Joining without the lock lets an upper task enqueue its children.
  while (!internal::joined->empty()) {
    auto thread = std::move(internal::joined->front());
    internal::joined->pop_front();
    lock.unlock();
    thread.join();
    internal::blocked_poll_streak = 0;
    lock.lock();
  }
  delete std::exchange(internal::joined, nullptr);
  internal::invokes_ended.store(internal::invokes_begun,
                                std::memory_order_release);
#endif
  internal::top_task = nullptr;
}

namespace internal {

void deallocate(void* addr, size_t length) {
  if (::munmap(addr, length) != 0) throw std::bad_alloc();
}

void* trim_mapping(void* addr, size_t mapped, size_t length, size_t alignment) {
  void* data = addr;
  size_t remaining = mapped;
  try {
    if (!std::align(alignment, length, data, remaining)) throw std::bad_alloc();
    if (mapped != remaining) {
      deallocate(addr, mapped - remaining);
      addr = data;
      mapped = remaining;
    }
    if (mapped != length)
      deallocate(static_cast<char*>(addr) + length, mapped - length);
    return addr;
  } catch (...) {
    deallocate(addr, mapped);
    throw;
  }
}

void* allocate_aligned(size_t length, size_t alignment) {
  const size_t page = ::getpagesize();
  // Only objects aligned beyond a page need extra space. For these,
  // sizeof(T) is a multiple of the page size, so both trims remove
  // whole pages. Keep zero-length requests at zero.
  const size_t extra = alignment > page && length != 0 ? alignment - page : 0;
  if (length > std::numeric_limits<size_t>::max() - extra)
    throw std::bad_array_new_length();
  const auto mapped = length + extra;
  void* addr = ::mmap(nullptr, mapped, PROT_READ | PROT_WRITE,
                      MAP_SHARED | MAP_ANONYMOUS, /*fd=*/-1, /*offset=*/0);
  if (addr == MAP_FAILED) throw std::bad_alloc();
  return extra ? trim_mapping(addr, mapped, length, alignment) : addr;
}

}  // namespace internal

}  // namespace tapa
