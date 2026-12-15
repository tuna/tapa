// Private implementation header: coroutine worker and thread-pool scheduler.
// Included only from task.cpp inside the #if TAPA_ENABLE_COROUTINE block.
// Not part of the public API.

#pragma once

// --- worker ----------------------------------------------------------------
// A single OS thread that owns a set of coroutines and round-robins them.

class worker {
  std::queue<instance> tasks;
  mutex mtx;
  condition_variable task_cv;
  bool done = false;
  std::atomic_int signal{0};
  const function<void()> joined;
  std::thread thread;

  void run() {
    std::list<push_type> coroutines;
    for (;;) {
      {
        unique_lock lock(mtx);
        task_cv.wait(lock, [&] {
          return done || !coroutines.empty() || !tasks.empty();
        });
        if (done && tasks.empty()) {
          task_cancelled = true;  // Destroying the list unwinds each coroutine.
          return;
        }

        while (!tasks.empty()) {
          auto start = [this, task = std::move(tasks.front())](
                           pull_type& handle) mutable {
            current_handle = &handle;
            run_instance(task);
            if (!task.detached) joined();
          };
          // Allow large local arrays on a task's stack.
          coroutines.emplace_back(coroutine_stack(8 * 1024 * 1024),
                                  std::move(start));
          tasks.pop();
        }
      }

      debug = signal.exchange(0) != 0;
      for (auto it = coroutines.begin(); it != coroutines.end();) {
        (*it)();
        current_handle = nullptr;
        current_instance = &root_instance;
        if (*it) {
          ++it;
        } else {
          it = coroutines.erase(it);
        }
      }
    }
  }

 public:
  explicit worker(function<void()> joined)
      : joined(std::move(joined)), thread([this] { run(); }) {}

  void add_task(instance&& task) {
    {
      unique_lock lock(this->mtx);
      this->tasks.push(std::move(task));
    }
    this->task_cv.notify_one();
  }

  void send(int signal) { this->signal = signal; }

  // Ends the thread once the coroutine running now yields; its round
  // finishes first, and so does a round for tasks it schedules here.
  void stop() {
    if (!this->thread.joinable()) return;
    {
      unique_lock lock(this->mtx);
      this->done = true;
    }
    this->task_cv.notify_all();
    this->thread.join();
  }

  ~worker() { this->stop(); }
};

// --- thread_pool -----------------------------------------------------------
// Round-robin dispatcher across a fixed set of workers.

void signal_handler(int signal);

class thread_pool {
  mutex worker_mtx;
  condition_variable wait_cv;
  size_t joined_tasks = 0;
  std::list<worker> workers;
  decltype(workers)::iterator it;

  mutex cleanup_mtx;
  std::list<function<void()>> cleanup_tasks;

  // The program's own handler, which `signal_handler` replaces while the
  // pool it reaches exists.
  void (*previous_sigint)(int);

 public:
  thread_pool() {
    previous_sigint = signal(SIGINT, signal_handler);
    ensure_split_stack_runtime_ready();
    size_t worker_count;
    if (auto concurrency = getenv("TAPA_CONCURRENCY")) {
      // Below one, as when it does not parse, falls back to one below.
      worker_count = std::max(atoi(concurrency), 0);
    } else {
      worker_count = get_physical_core_count();
    }
    if (worker_count == 0) worker_count = 1;
    for (size_t i = 0; i < worker_count; ++i) {
      workers.emplace_back([this] {
        unique_lock lock(worker_mtx);
        if (--joined_tasks == 0) wait_cv.notify_all();
      });
    }
    it = workers.begin();
  }

  void add_task(instance&& task) {
    unique_lock lock(this->worker_mtx);
    const bool join = !task.detached;
    it->add_task(std::move(task));
    // The worker cannot decrement this until worker_mtx is released.
    // Count only after enqueueing succeeds.
    if (join) ++joined_tasks;
    ++it;
    if (it == this->workers.end()) it = this->workers.begin();
  }

  void add_cleanup_task(const function<void()>& f) {
    unique_lock lock(this->cleanup_mtx);
    this->cleanup_tasks.push_back(f);
  }

  void run_cleanup_tasks() {
    unique_lock lock(this->cleanup_mtx);
    for (auto& task : this->cleanup_tasks) {
      task();
    }
    this->cleanup_tasks.clear();
  }

  void wait() {
    // A running upper task can enqueue children on any worker, including
    // one that was idle earlier. Its children are counted before it returns.
    unique_lock lock(this->worker_mtx);
    this->wait_cv.wait(lock, [this] { return this->joined_tasks == 0; });
  }

  void send(int signal) {
    for (auto& worker : this->workers) worker.send(signal);
  }

  // Stops every worker. A detached task may be running, and may construct a
  // `task` or schedule more, so the caller holds no lock they take.
  void stop() {
    for (auto& worker : this->workers) worker.stop();
  }

  ~thread_pool() {
    signal(SIGINT, previous_sigint);
    unique_lock lock(this->worker_mtx);
    this->workers.clear();
  }
};
