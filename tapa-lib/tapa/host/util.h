// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include "tapa/base/util.h"

namespace tapa {

inline void wait() noexcept {}  // no clock in CPU simulation
inline void wait(int) noexcept {}

template <typename T, size_t Depth = 1>
T reg(T x) {
  return x;
}

}  // namespace tapa
