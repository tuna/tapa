#pragma once

#include <cstdint>

#include <tapa.h>

// One 512-bit memory beat or a burst of 16 scalar beats.
constexpr int kTile = 16;
using Tile = tapa::vec_t<float, kTile>;

#if defined(TAPA_TARGET_AIE_)
using Nibble = unsigned _BitInt(4);
#else
using Nibble = tapa::u<4>;
#endif
using Nibbles = tapa::vec_t<Nibble, 8>;
constexpr int kReadIndex = 17;
constexpr int kWriteIndex = 19;

void Top(tapa::mmap<Tile> first, tapa::mmap<float> src, tapa::mmap<float> dst,
         uint64_t n, tapa::mmap<Nibbles> words);
