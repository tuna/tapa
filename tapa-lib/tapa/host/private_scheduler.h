// Private implementation header: coroutine worker and thread-pool scheduler.
// Included only from task.cpp inside the #if TAPA_ENABLE_COROUTINE block.
// Not part of the public API.

#pragma once

// --- worker ----------------------------------------------------------------
// A single OS thread that owns a set of coroutines and round-robins them.

class worker {
  std::queue<instance> tasks;
  std::mutex mtx;
  std::condition_variable task_cv;
  bool done = false;
  std::atomic_int signal{0};
  std::thread thread;

  void run() {
    std::list<push_type> coroutines;
    for (;;) {
      {
        std::unique_lock lock(mtx);
        task_cv.wait(lock, [&] {
          return done || !coroutines.empty() || !tasks.empty();
        });
        if (done && tasks.empty()) {
          task_cancelled = true;  // Destroying the list unwinds each coroutine.
          return;
        }

        while (!tasks.empty()) {
          auto start =
              [task = std::move(tasks.front())](pull_type& handle) mutable {
                current_handle = &handle;
                run_instance(task);
                if (!task.detached) complete_joined_task();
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
  worker() : thread([this] { run(); }) {}

  void add_task(instance&& task) {
    {
      std::lock_guard lock(mtx);
      tasks.push(std::move(task));
    }
    task_cv.notify_one();
  }

  void send(int value) { signal = value; }

  // Ends the thread once the coroutine running now yields; its round
  // finishes first, and so does a round for tasks it schedules here.
  void stop() {
    if (!thread.joinable()) return;
    {
      std::lock_guard lock(mtx);
      done = true;
    }
    task_cv.notify_all();
    thread.join();
  }

  ~worker() { stop(); }
};

// --- thread_pool -----------------------------------------------------------
// Round-robin dispatcher across a fixed set of workers.

class thread_pool {
  std::vector<worker> workers;
  size_t next = 0;

  std::mutex cleanup_mtx;
  std::list<std::function<void()>> cleanup_tasks;

 public:
  // The scheduler lock protects dispatch and completion. Keep this wait
  // with the pool. SIGINT can exit with the host still inside wait().
  size_t joined = 0;
  std::condition_variable idle;

  thread_pool() : workers(worker_count()) {}

  void add_task(instance&& task) {
    workers[next].add_task(std::move(task));
    if (++next == workers.size()) next = 0;
  }

  void add_cleanup_task(std::function<void()> f) {
    std::lock_guard lock(cleanup_mtx);
    cleanup_tasks.push_back(std::move(f));
  }

  void run_cleanup_tasks() {
    std::lock_guard lock(cleanup_mtx);
    for (auto& task : cleanup_tasks) {
      task();
    }
    cleanup_tasks.clear();
  }

  void send(int signal) {
    for (auto& worker : workers) worker.send(signal);
  }

  // Stops every worker. A detached task may be running, and may construct a
  // `task` or schedule more, so the caller holds no lock they take.
  void stop() {
    for (auto& worker : workers) worker.stop();
  }
};
