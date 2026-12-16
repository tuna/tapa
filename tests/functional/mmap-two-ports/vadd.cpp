// One task takes one buffer through two ports: it reads the first half
// through one and writes the second half through the other.

#include "vadd.h"

// The writable task port can feed a read-only helper.
inline float Load(tapa::mmap<const float> src, uint64_t i) { return src[i]; }

// Both memory arguments must keep separate master and address pins.
// Their names collide after case folding and escaping the keyword input.
void Copy(uint64_t input_r, tapa::mmap<float> INPUT_r, uint64_t input,
          tapa::mmap<float> INPUT_r_r) {
  for (uint64_t i = 0; i < input; ++i)
    INPUT_r_r[input_r + i] = Load(INPUT_r, i) * 2;
}

void Top(tapa::mmap<float> mem, uint64_t n) {
  tapa::task().invoke(Copy, n, mem, n, mem);
}
