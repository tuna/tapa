// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include "tapa/base/invoke.h"

namespace tapa {

// Use the same builder type without opening a host scheduling scope.
inline task::task(const char* function) : function_(function) {}
inline task::~task() = default;

template <typename Func, typename... Args>
inline task& task::invoke(Func&& func, executable::parameter, Args&&... args) {
  return invoke<join>(std::forward<Func>(func), "",
                      std::forward<Args>(args)...);
}

template <internal::InvokeMode mode, typename Func, typename... Args>
inline void task::invoke_as(const char*, const char*, int, Func&& func,
                            Args&&... args) {
  func(std::forward<Args>(args)...);
}

}  // namespace tapa
