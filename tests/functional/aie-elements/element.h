#pragma once

#include <cstdint>

#include <tapa.h>

struct Pair {
  // Metadata independent of the 128-bit stream payload.
  static constexpr int width = 32;
  uint64_t x = 0;
  uint64_t y = 0;
};

using Vec3 = tapa::vec_t<float, 3>;
using Samples = tapa::vec_t<uint16_t, 16>;
using Packed = tapa::vec_t<uint32_t, 8>;

void Elements(tapa::mmap<Pair> pair_a, tapa::mmap<Pair> pair_b,
              tapa::mmap<Pair> pair_c, tapa::mmap<Vec3> vec_a,
              tapa::mmap<Vec3> vec_b, tapa::mmap<Vec3> vec_c,
              tapa::mmap<Samples> samples, tapa::mmap<Packed> packed, int n);
