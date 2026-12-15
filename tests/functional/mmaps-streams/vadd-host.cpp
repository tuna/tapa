// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#include <gflags/gflags.h>
#include <tapa.h>

#include "../eot/vadd-host.h"

void VecAdd(tapa::mmaps<float, 4> a, tapa::mmaps<float, 4> b,
            tapa::mmaps<float, 4> c, uint64_t n);

DEFINE_string(bitstream, "", "path to bitstream file, run csim if empty");

int main(int argc, char* argv[]) {
  return vadd_test::RunRows<4>(
      argc, argv, [](auto& a, auto& b, auto& c, const uint64_t n) {
        tapa::read_only_mmaps<float, 4> a_memory(a);
        const tapa::read_only_mmaps<float, 4> b_memory(b);
        tapa::write_only_mmaps<float, 4> c_memory(c);
        return tapa::invoke(VecAdd, FLAGS_bitstream, a_memory, b_memory,
                            c_memory, n);
      });
}
