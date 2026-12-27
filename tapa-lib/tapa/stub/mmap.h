// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include "tapa/base/mmap.h"
#include "tapa/base/mmap_view.h"
#include "tapa/stub/stream.h"
#include "tapa/stub/vec.h"

namespace tapa {

template <typename T>
class async_mmap {
#include "tapa/base/async_mmap.inc"

  void operator()();
  static async_mmap schedule(mmap<T> mem);
};

}  // namespace tapa
