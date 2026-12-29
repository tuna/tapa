#pragma once

// The AI Engine target of `tapa.h`, selected by `TAPA_TARGET_AIE_`. It
// compiles one AI Engine task's variant of the rewritten tree: that task's
// body sees the stream and vector types below, while every other task is a
// signature stub, so the PL-only port types only need to be declared.

#include <cstddef>
#include <cstdint>

#include "tapa/base/logging_dummy.h"
#include "tapa/base/stream.h"
#include "tapa/base/task.h"

#include "tapa/aie/mmap.h"
#include "tapa/aie/stream.h"
#include "tapa/aie/vec.h"

// The core shares the host's wait and reg semantics without a PL clock.
#include "tapa/host/util.h"

namespace tapa {

namespace internal {

template <bool Expected = false>
inline void discarded_aie_branch() {
  static_assert(Expected,
                "AI Engine if constexpr selected a branch discarded during "
                "TAPA analysis");
}

}  // namespace internal

template <typename T>
class mmap;
template <typename T, uint64_t S>
class mmaps;
template <typename T, int chan_count, int64_t chan_size>
class hmap;
template <typename T, uint64_t N = kStreamDefaultDepth,
          uint64_t SimulationDepth = N>
class stream;
template <typename T, uint64_t S, uint64_t N = kStreamDefaultDepth,
          uint64_t SimulationDepth = N>
class streams;

}  // namespace tapa
