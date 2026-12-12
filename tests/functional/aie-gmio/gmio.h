#pragma once

#include <tapa.h>

// Elements per frame.
constexpr int kFrame = 64;
constexpr int kLanes = 2;

void Pipeline(tapa::istreams<int, kLanes>& src,
              tapa::ostreams<int, kLanes>& dst, int factor, int n);
