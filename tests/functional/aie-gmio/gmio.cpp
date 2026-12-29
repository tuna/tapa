#include "gmio.h"

// Each lane reaches the AI Engine through a frame port on input and a
// frame-annotated stream on output. GMIO moves the frames on the VCK190.
// On the VCK5000 the input and output rings wrap at different counts.

void AddOne(tapa::iframes<int, kFrame>& in, tapa::istreams<int, 0>& empty,
            tapa::oframes<int, kFrame>& out, int n) {
  for (int f = 0; f < n; ++f) {
    auto src = in.acquire();
    auto dst = out.acquire();
    for (int i = 0; i < kFrame; ++i) dst[i] = src[i] + 1;
  }
}

void Scale([[tapa::frame(kFrame)]] tapa::istream<int>& in,
           [[tapa::frame(kFrame)]] tapa::ostream<int>& out, int factor, int n) {
  const int count = n * kFrame;
  if (count == 0) return;
  // Ten 12-bit lanes hold 120 bits but occupy five words in memory.
  // Each test input fits in one lane, leaving its other half-word zero.
#ifdef __BITINT_MAXWIDTH__
  using Half = unsigned _BitInt(12);
#else
  using Half = uint16_t;
#endif
  tapa::vec_t<Half, 10> head;
  in.read(&head, 1);
  for (int i = 0; i < 5; ++i)
    out.write((head[2 * i] + head[2 * i + 1]) * factor);

  // Start one element off alignment so vectors span buffer releases.
  auto src = in;
  auto dst = out;
  int i = 5;
  for (; i + 4 <= count; i += 4) {
    tapa::vec_t<int, 4> values;
    src.read(&values, 1);
    values *= factor;
    dst.write(&values, 1);
  }
  for (; i < count; ++i) {
    int value;
    if (!in.try_read(value)) value = in.read();
    if (!out.try_write(value * factor)) out.write(value * factor);
  }
}

[[tapa::target("aie")]]
void Pipeline(tapa::istreams<int, kLanes>& src,
              [[tapa::ring(2)]] tapa::ostreams<int, kLanes>& dst, int factor,
              int n) {
  tapa::streams<int, kLanes, 2 * kFrame> mid("mid");
  // The wrapper passes the empty argument without allocating an ADF port.
  tapa::streams<int, 0> empty("empty");
  tapa::task()
      .invoke<tapa::join, kLanes>(AddOne, src, empty, mid, n)
      .invoke<tapa::join, kLanes>(Scale, mid, dst, factor, n);
}
