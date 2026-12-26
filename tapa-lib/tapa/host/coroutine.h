// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include <cstdint>
#include <functional>
#include <string>
#include <utility>

namespace tapa {
namespace internal {

// Where an invoke's task instance sits, which names its stream logs (see
// `instance_path`): its parent's path, the invoke's own name ("" if it has
// none), its position among the parent's invokes, and its position among
// the parent's invokes of the same task.
struct invoke_slot {
  std::string parent;
  std::string name;
  int index = 0;
  int task_index = 0;
};

// Runs `f` as a task, the instance of `slot` if not null.
void schedule(bool detach, const std::function<void()>&,
              const invoke_slot* slot = nullptr);
// Hand an already bound invocation to the worker without copying its ports.
void submit(bool detach, std::function<void()> body,
            const invoke_slot* slot = nullptr);
void schedule_cleanup(const std::function<void()>&);

// The path of the running task instance, whose body is the function
// `function` (as `__builtin_FUNCTION` names it): empty in the top-level
// task; else its parent's path and, joined by '.', the invoke's name, or
// `<function>_<k>` for the k-th of the parent's invokes of this task.
std::string instance_path(const char* function);
std::string join_path(const std::string& parent, const std::string& child);

// Takes the next invoke of `task` (its function or functor) by the running
// instance, whose body is the function `invoker`.
invoke_slot next_invoke_slot(const char* invoker, const void* task,
                             const std::string& name);

// The top-level task starts over: its invokes are numbered from 0 again.
void reset_root_instance();

// While an invoke binds its arguments, which invoke and parameter (null when
// none), and the log path prefix an async_mmap built then takes:
// `<parent path>.<invoke name, else index>.<parameter index>`.
void set_binding(const invoke_slot* slot, int param);
std::string binding_log_prefix();

// A conversion can invoke another task or yield to one on the same worker.
// Both start with no binding and restore the conversion's on return.
class binding_scope {
 public:
  binding_scope();
  binding_scope(const binding_scope&) = delete;
  ~binding_scope();

 private:
  const std::pair<const invoke_slot*, int> previous_;
};

// Yield to the scheduler, naming what the caller is blocked on.
//
// The reason is formatted only when stream debugging is on, and the
// non-coroutine build ignores it outright — but a blocked producer/consumer
// pair yields once per element, so callers must not build a message eagerly.
// Both overloads take pieces the caller already holds (`get_name()` returns a
// reference) so a yield costs no allocation.
void yield(const char* reason);
void yield(const std::string& channel_name, const char* state);

// The scheduler is unwinding detached work. Destructors must not block
// on another stream while unwinding from a yield.
extern thread_local bool task_cancelled;

// How many times in a row this thread has found itself unable to proceed.
//
// A thread that cannot make progress backs off progressively, from handing
// the CPU over to sleeping, so a genuinely idle thread costs no spin. But a
// producer/consumer pair alternates between blocking and making progress, and
// with no reset the streak would climb until every poll slept a millisecond
// again — which is the whole cost of a simulation without coroutines. Any
// successful poll clears it.
extern thread_local int blocked_poll_streak;

// How many blocked polls this thread has made since a poll last succeeded.
//
// The streak drives backoff outside a coroutine. This count feeds the
// stall detector on either scheduler. A blocked coroutine still runs
// every round, so only a successful channel poll resets the count.
extern thread_local uint64_t blocked_poll_count;

inline void note_poll_progress() {
  blocked_poll_streak = 0;
  blocked_poll_count = 0;
}

// Warn once when a channel stays blocked past the stall threshold.
//
// Called only from the blocked path, so the clock reads land where the
// simulation is already waiting and the success path stays free.
void note_blocked_poll(const std::string& channel_name, const char* state);

// Seconds parsed out of `TAPA_STALL_WARN_SECONDS`, as nanoseconds; 0 disables
// the warning. Exposed for testing; `text` may be null or empty for "unset".
uint64_t parse_stall_warn_seconds(const char* text);

// Suppress stall warnings while the host waits for a device.
void note_frt_instance_scheduled();
void note_frt_instance_finished();
}  // namespace internal
}  // namespace tapa
