#include "gmio.h"

// Each lane reaches the AI Engine through a frame port on input and a
// frame-annotated stream on output. GMIO moves the frames on the VCK190.
// On the VCK5000 the input and output rings wrap at different counts.

void AddOne(tapa::iframes<int, kFrame>& in, tapa::oframes<int, kFrame>& out,
            int n) {
  for (int f = 0; f < n; ++f) {
    auto src = in.acquire();
    auto dst = out.acquire();
    for (int i = 0; i < kFrame; ++i) dst[i] = src[i] + 1;
  }
}

void Scale([[tapa::frame(kFrame)]] tapa::istream<int>& in,
           [[tapa::frame(kFrame)]] tapa::ostream<int>& out, int factor, int n) {
  // Start one element into the frame so vectors span buffer releases.
  const int count = n * kFrame;
  if (count == 0) return;
  out.write(in.read() * factor);
  int i = 1;
  for (; i + 4 <= count; i += 4) {
    tapa::vec_t<int, 4> values;
    in.read(&values, 1);
    values *= factor;
    out.write(&values, 1);
  }
  for (; i < count; ++i) out.write(in.read() * factor);
}

[[tapa::target("aie")]]
void Pipeline(tapa::istreams<int, kLanes>& src,
              [[tapa::ring(2)]] tapa::ostreams<int, kLanes>& dst, int factor,
              int n) {
  tapa::streams<int, kLanes, 2 * kFrame> mid("mid");
  tapa::task()
      .invoke<tapa::join, kLanes>(AddOne, src, mid, n)
      .invoke<tapa::join, kLanes>(Scale, mid, dst, factor, n);
}
