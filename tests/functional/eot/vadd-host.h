#pragma once

#include <cstdint>
#include <cstdlib>
#include <iostream>
#include <limits>
#include <vector>

#include <gflags/gflags.h>

namespace vadd_test {

// Each row is one independent memory region. Keep the input and expected
// output arithmetic here and the exact tagged arguments in each host.
template <int M, typename Invoke>
int RunRows(int argc, char* argv[], Invoke invoke, uint64_t first_row = 0) {
  gflags::ParseCommandLineFlags(&argc, &argv, /*remove_flags=*/true);
  const uint64_t n = argc > 1 ? std::atoll(argv[1]) : 1024 * 1024;
  std::vector<float> a[M], b[M], c[M];
  for (int i = 0; i < M; ++i) {
    a[i] = std::vector<float>(n);
    b[i] = std::vector<float>(n);
    c[i] = std::vector<float>(n);
    for (uint64_t j = 0; j < n; ++j) {
      const float value = static_cast<float>((first_row + i) * j);
      a[i][j] = value;
      b[i][j] = value * 2;
    }
  }
  const int64_t elapsed = invoke(a, b, c, n);
  std::clog << "kernel time: " << elapsed * 1e-9 << " s" << std::endl;
  std::clog.precision(std::numeric_limits<float>::max_digits10);

  constexpr uint64_t kLimit = 10;
  uint64_t errors = 0;
  for (int i = 0; i < M; ++i) {
    for (uint64_t j = 0; j < n; ++j) {
      const float expected = a[i][j] + b[i][j];
      if (c[i][j] == expected) continue;
      if (errors < kLimit) {
        std::clog << "expected: " << expected << ", actual: " << c[i][j]
                  << std::endl;
      } else if (errors == kLimit) {
        std::clog << "...";
      }
      ++errors;
    }
  }
  if (errors > kLimit) {
    std::clog << " (+" << errors - kLimit << " more errors)" << std::endl;
  }
  std::clog << (errors ? "FAIL!" : "PASS!") << std::endl;
  return errors ? 1 : 0;
}

// A plain mmap starts with j and 2*j. A singleton mmaps still uses row 0.
template <typename Invoke>
int Run(int argc, char* argv[], Invoke invoke) {
  return RunRows<1>(
      argc, argv,
      [&](auto& a, auto& b, auto& c, const uint64_t n) {
        return invoke(a[0], b[0], c[0], n);
      },
      /*first_row=*/1);
}

}  // namespace vadd_test
