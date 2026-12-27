#pragma once

#include <cstddef>
#include <string>
#include <type_traits>
#include <utility>

#include "tapa/base/task.h"

namespace tapa {

/// Overrides the executable target for @c tapa::task::invoke.
class executable {
 public:
  explicit executable(std::string path) : path_(std::move(path)) {}

  // Not copyable or movable.
  executable(const executable& other) = delete;
  executable& operator=(const executable& other) = delete;

 private:
  friend struct task;
  // C++14 requires an accessible copy constructor even for a temporary.
  // C++17 constructs the parameter in place, including const prvalues.
  using parameter =
      std::conditional_t<__cplusplus >= 201703L, executable, executable&&>;
  const std::string path_;
};

/// Parent task that instantiates and joins/detaches child task instances.
struct task {
  /// @p function places the instances in the design for stream logging.
#if defined(TAPA_TARGET_XILINX_HLS_)
  explicit task(const char* function = nullptr);
#else
  explicit task(const char* function = __builtin_FUNCTION());
#endif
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
    invoke_as<mode>(function_, name, -1, std::forward<Func>(func),
                    std::forward<Args>(args)...);
    return *this;
  }

  template <internal::InvokeMode mode, int n, typename Func, typename... Args>
  task& invoke(Func&& func, Args&&... args) {
    return invoke<mode, n>(std::forward<Func>(func), "",
                           std::forward<Args>(args)...);
  }

  // Only a named replica gets a suffix. A negative index keeps the name.
  template <internal::InvokeMode mode, int n, typename Func, typename... Args,
            size_t name_size>
  task& invoke(Func&& func, const char (&name)[name_size], Args&&... args) {
    for (int i = 0; i < n; ++i) {
      // Forward seq as an rvalue for every replica. Its accessor advances
      // the same position counter without moving from it.
      invoke_as<mode>(function_, name, name_size > 1 ? i : -1,
                      std::forward<Func>(func), std::forward<Args>(args)...);
    }
    return *this;
  }

  /// Host-only invoke with @c executable to override execution target.
  /// Must be called before any direct @c tapa::stream reader/writer.
  template <typename Func, typename... Args>
  task& invoke(Func&& func, executable::parameter exe, Args&&... args);

 private:
  const char* function_;

  template <internal::InvokeMode mode, typename Func, typename... Args>
  static void invoke_as(const char*, const char*, int, Func&& func,
                        Args&&... args);
};

}  // namespace tapa
