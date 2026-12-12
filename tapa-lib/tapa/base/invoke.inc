// Public members of tapa::task. The analyzer identifies named calls and
// replication from these overloads. Only a named replica adds a suffix.
// A negative replica index leaves the name unchanged.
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
  return invoke_as<mode>(name, -1, std::forward<Func>(func),
                         std::forward<Args>(args)...);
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
    // Forward seq as an rvalue for every replica. Its accessor advances
    // the same position counter without moving from it.
    invoke_as<mode>(name, name_size > 1 ? i : -1, std::forward<Func>(func),
                    std::forward<Args>(args)...);
  }
  return *this;
}
