// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#include <gflags/gflags.h>
#include <tapa.h>

#include "../eot/vadd-host.h"

void VecAddNested(tapa::mmap<float> a_array, tapa::mmap<float> b_array,
                  tapa::mmap<float> c_array, uint64_t n);

DEFINE_string(bitstream, "", "path to bitstream file, run csim if empty");

int main(int argc, char* argv[]) {
  return vadd_test::Run(
      argc, argv, [](auto& a, auto& b, auto& c, const uint64_t n) {
        return tapa::invoke(
            VecAddNested, FLAGS_bitstream, tapa::read_only_mmap<float>(a),
            tapa::read_only_mmap<float>(b), tapa::write_only_mmap<float>(c), n);
      });
}
