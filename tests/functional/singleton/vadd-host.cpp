// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#include <gflags/gflags.h>
#include <tapa.h>

#include "../eot/vadd-host.h"
#include "vadd.h"

void VecAdd(tapa::mmaps<float, M> a, tapa::mmaps<float, M> b,
            tapa::mmaps<float, M> c, uint64_t n);

DEFINE_string(bitstream, "", "path to bitstream file, run csim if empty");

int main(int argc, char* argv[]) {
  return vadd_test::RunRows<M>(
      argc, argv, [](auto& a, auto& b, auto& c, const uint64_t n) {
        return tapa::invoke(VecAdd, FLAGS_bitstream,
                            tapa::read_only_mmaps<float, M>(a),
                            tapa::read_only_mmaps<float, M>(b),
                            tapa::write_only_mmaps<float, M>(c), n);
      });
}
