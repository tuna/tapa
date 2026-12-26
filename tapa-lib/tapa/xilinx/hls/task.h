// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

// Share the analyzer's exact overload set. Only HLS executes the bodies.
#include "tapa/stub/task.h"

namespace tapa {

template <typename Func, typename... Args>
inline task& task::invoke(Func&& func, executable, Args&&... args) {
  return invoke<join>(std::forward<Func>(func), "",
                      std::forward<Args>(args)...);
}

template <internal::InvokeMode mode, typename Func, typename... Args>
inline task& task::invoke_as(const char*, int, Func&& func, Args&&... args) {
  func(std::forward<Args>(args)...);
  return *this;
}

}  // namespace tapa
