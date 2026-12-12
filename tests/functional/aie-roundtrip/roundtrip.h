#pragma once

#include <cstdint>

#include <tapa.h>

using vec16i = tapa::vec_t<int32_t, 16>;

void RoundTrip(tapa::mmap<vec16i> src, tapa::mmap<vec16i> dst, int n);
