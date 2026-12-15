#include <cstdint>
#include <cstdlib>
#include <iostream>
#include <vector>

#include <gflags/gflags.h>
#include <tapa.h>

#include "scale.h"

DEFINE_string(bitstream, "", "path to bitstream file, run csim if empty");

int main(int argc, char* argv[]) {
  gflags::ParseCommandLineFlags(&argc, &argv, /*remove_flags=*/true);
  const uint64_t n = argc > 1 ? atoll(argv[1]) : 16 * kTile;
  if (n == 0 || n % (4 * kTile) != 0) {
    std::clog << "n = " << n << " is not a positive multiple of " << 4 * kTile
              << ": each quarter is whole tiles" << std::endl;
    return EXIT_FAILURE;
  }

  std::vector<float, tapa::aligned_allocator<float>> src(n);
  std::vector<float, tapa::aligned_allocator<float>> dst(n, -1);
  for (uint64_t i = 0; i < n; ++i) src[i] = static_cast<float>(i);

  std::vector<float, tapa::aligned_allocator<float>> first(src.begin(),
                                                           src.begin() + n / 4);
  std::vector<Nibbles, tapa::aligned_allocator<Nibbles>> words(
      kWriteIndex + 1, tapa::make_vec<Nibbles::length>(Nibble{0}));
  for (int i = 0; i < Nibbles::length; ++i) words[kReadIndex][i] = i + 1;
  auto wide = tapa::make_vec<Wide::length>(Signed{0});
  tapa::invoke(Top, FLAGS_bitstream,
               tapa::read_write_mmap<float>(first).vectorized<kTile>(),
               tapa::read_only_mmap<float>(src),
               tapa::write_only_mmap<float>(dst), n,
               tapa::read_write_mmap<Nibbles>(words),
               tapa::write_only_mmap<Wide>(&wide, 1));

  uint64_t errors = 0;
  for (int i = 0; i < Wide::length; ++i) {
    if (int64_t(wide[i]) != Nibbles::length - i - (int64_t{1} << 32)) {
      std::clog << "incorrect signed lane " << i << std::endl;
      ++errors;
    }
  }
  for (int i = 0; i < Nibbles::length; ++i) {
    if (words[kWriteIndex][i] != Nibbles::length - i) {
      std::clog << "incorrect nibble " << i << std::endl;
      ++errors;
    }
  }
  for (uint64_t i = 0; i < n; ++i) {
    const float result = i < n / 4 ? first[i] : dst[i];
    if (result != 2 * src[i]) {
      if (errors < 5) {
        std::clog << "dst[" << i << "] = " << result << ", want " << 2 * src[i]
                  << std::endl;
      }
      ++errors;
    }
  }
  std::clog << (errors == 0 ? "PASS!" : "FAIL!") << std::endl;
  return errors == 0 ? EXIT_SUCCESS : EXIT_FAILURE;
}
