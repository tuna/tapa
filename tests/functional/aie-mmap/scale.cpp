#include "scale.h"

// Drain each batch before the next one can fill the response FIFO.
template <typename Responses>
void WaitForWrites(Responses& responses, uint64_t count) {
  for (uint64_t acked = 0; acked < count;) {
    acked += uint64_t{responses.read()} + 1;
  }
}

// Doubles quarters [first, first + count) of the `n` floats of `src` into
// `dst`, a tile at a time, requesting the next tile before computing this
// one so the round trip to memory hides behind the computation.
[[tapa::target("aie")]] void Scale(tapa::async_mmap<float>& src,
                                   tapa::async_mmap<float>& dst, uint64_t n,
                                   int first, int count) {
  const uint64_t offset = first * (n / 4);
  const uint64_t tiles = count * (n / 4) / kTile;
  float tile[kTile];
  src.read_addr.write({offset, kTile});
  for (uint64_t t = 0; t < tiles; ++t) {
    if (t + 1 < tiles) src.read_addr.write({offset + (t + 1) * kTile, kTile});
    src.read_data.read(tile, kTile);
    for (int i = 0; i < kTile; ++i) tile[i] *= 2;
    dst.write_addr.write({offset + t * kTile, kTile});
    dst.write_data.write(tile, kTile);
    WaitForWrites(dst.write_resp, kTile);
  }
}

// An AI Engine upper task handing on its async_mmap, to one task.
[[tapa::target("aie")]] void Forward(tapa::async_mmap<float>& src,
                                     tapa::async_mmap<float>& dst, uint64_t n) {
  tapa::task().invoke(Scale, src, dst, n, 3, 1);
}

// An AI Engine upper task handing on an mmap: each of its tasks takes it as
// its own async_mmap.
[[tapa::target("aie")]] void Halves(tapa::mmap<float> src,
                                    tapa::mmap<float> dst, uint64_t n) {
  tapa::task().invoke(Scale, src, dst, n, 2, 1).invoke(Forward, src, dst, n);
}

// A private AI Engine pipeline. Only the memory ports identify its side
// to the host. Running Double on the PL side would strand it on a stream
// whose producer is in the simulator.
[[tapa::target("aie")]] void Load(tapa::async_mmap<float>& src,
                                  tapa::ostream<float>& raw, uint64_t n) {
  for (uint64_t i = 0; i < n / 4; i += kTile) {
    src.read_addr.write({i, kTile});
    for (int j = 0; j < kTile; ++j) raw.write(src.read_data.read());
  }
}

[[tapa::target("aie")]] void Double(tapa::istream<float>& raw,
                                    tapa::ostream<float>& scaled, uint64_t n) {
  for (uint64_t i = 0; i < n / 4; ++i) scaled.write(2 * raw.read());
}

[[tapa::target("aie")]] void Store(tapa::istream<float>& scaled,
                                   tapa::async_mmap<float>& dst, uint64_t n) {
  for (uint64_t i = 0; i < n / 4; i += kTile) {
    dst.write_addr.write({i, kTile});
    for (int j = 0; j < kTile; ++j) dst.write_data.write(scaled.read());
    WaitForWrites(dst.write_resp, kTile);
  }
}

// The first two quarters from the top, the rest through AI Engine upper tasks.
void Top(tapa::mmap<float> src, tapa::mmap<float> dst, uint64_t n) {
  tapa::stream<float> raw("raw"), scaled("scaled");
  tapa::task()
      .invoke(Load, src, raw, n)
      .invoke(Double, raw, scaled, n)
      .invoke(Store, scaled, dst, n)
      .invoke(Scale, src, dst, n, 1, 1)
      .invoke(Halves, src, dst, n);
}
