// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include <string>
#include <utility>

#include "tapa/base/task.h"

namespace tapa {

struct executable {
  explicit executable(std::string path);
};

struct task {
#include "tapa/base/invoke.inc"

  template <typename Func, typename... Args>
  task& invoke(Func&& func, executable exe, Args&&... args) {
    return invoke<join>(std::forward<Func>(func), "",
                        std::forward<Args>(args)...);
  }

 private:
  template <internal::InvokeMode mode, typename Func, typename... Args>
  task& invoke_as(const char*, int, Func&& func, Args&&... args) {
    func(std::forward<Args>(args)...);
    return *this;
  }
};

}  // namespace tapa
