#pragma once

#include <cstdint>

#include <tapa.h>

// One 512-bit memory beat or a burst of 16 scalar beats.
constexpr int kTile = 16;
using Tile = tapa::vec_t<float, kTile>;

void Top(tapa::mmap<Tile> first, tapa::mmap<float> src, tapa::mmap<float> dst,
         uint64_t n);
