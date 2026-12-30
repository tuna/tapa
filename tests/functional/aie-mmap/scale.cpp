#include "scale.h"

// Both request and response channels can be passed to typed stream helpers.
void RequestTile(tapa::ostream<tapa::burst>& addr, uint64_t offset) {
  addr.write({offset, kTile});
}

// Drain each batch before the next one can fill the response FIFO.
void WaitForWrites(tapa::istream<uint8_t>& responses, uint64_t count) {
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
  RequestTile(src.read_addr, offset);
  for (uint64_t t = 0; t < tiles; ++t) {
    if (t + 1 < tiles) RequestTile(src.read_addr, offset + (t + 1) * kTile);
    src.read_data.read(tile, kTile);
    for (int i = 0; i < kTile; ++i) tile[i] *= 2;
    RequestTile(dst.write_addr, offset + t * kTile);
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
[[tapa::target("aie")]] void Load(tapa::async_mmap<Tile>& src,
                                  tapa::ostream<Tile>& raw, uint64_t n) {
  const uint64_t tiles = n / 4 / kTile;
  src.read_addr.write({0, tiles});
  for (uint64_t i = 0; i < tiles; ++i) raw.write(src.read_data.read());
}

[[tapa::target("aie")]] void Double(tapa::istream<Tile>& raw,
                                    tapa::ostream<Tile>& scaled, uint64_t n) {
  for (uint64_t i = 0; i < n / 4 / kTile; ++i) scaled.write(raw.read() * 2.f);
}

[[tapa::target("aie")]] void Store(tapa::istream<Tile>& scaled,
                                   tapa::async_mmap<Tile>& dst, uint64_t n) {
  const uint64_t tiles = n / 4 / kTile;
  // Bound the number of outstanding responses even if memory replies
  // once per vector. A full response FIFO would stall further writes.
  constexpr uint64_t kBatch = 16;
  for (uint64_t i = 0; i < tiles; i += kBatch) {
    const uint64_t count = tiles - i < kBatch ? tiles - i : kBatch;
    dst.write_addr.write({i, count});
    for (uint64_t j = 0; j < count; ++j) dst.write_data.write(scaled.read());
    WaitForWrites(dst.write_resp, count);
  }
}

// The same type uses 64 bits on the memory channels and 32 on each
// ordinary stream. Route through the PL to exercise both boundaries.
[[tapa::target("aie")]] void ReadWord(tapa::async_mmap<Nibbles>& src,
                                      tapa::ostream<Nibbles>& out) {
  // Address ports support full() even on the AI Engine.
  while (src.read_addr.full()) {
  }
  src.read_addr.write(kReadIndex);
  tapa::fence();
  out.write(src.read_data.read());
}

void Reverse(tapa::istream<Nibbles>& in, tapa::ostream<Nibbles>& out) {
  const auto word = in.read();
  Nibbles reversed;
  for (int i = 0; i < Nibbles::length; ++i)
    reversed[i] = word[Nibbles::length - 1 - i];
  out.write(reversed);
}

// Negative 33-bit values have 31 padding bits per lane. Replay
// compares every word of the two beats carrying these four lanes.
[[tapa::target("aie")]] void Widen(tapa::istream<Nibbles>& in,
                                   tapa::ostream<Nibbles>& out,
                                   tapa::async_mmap<Wide>& dst) {
  const auto word = in.read();
  out.write(word);
  Wide values;
  for (int i = 0; i < Wide::length; ++i)
    values[i] = int64_t(word[i]) - (int64_t{1} << 32);
  dst.write_addr.write(0);
  dst.write_data.write(values);
  tapa::fence();
  dst.write_resp.read();
}

[[tapa::target("aie")]] void WriteWord(tapa::istream<Nibbles>& in,
                                       tapa::async_mmap<Nibbles>& dst) {
  dst.write_addr.write(kWriteIndex);
  dst.write_data.write(in.read());
  tapa::fence();
  dst.write_resp.read();
}

// The first quarter is in place. Each tile flows from Load through Double
// before Store can overwrite it. The other quarters use scalar memory beats.
void Top(tapa::mmap<Tile> first, tapa::mmap<float> src, tapa::mmap<float> dst,
         uint64_t n, tapa::mmap<Nibbles> words, tapa::mmap<Wide> wide) {
  tapa::stream<Tile> raw("raw"), scaled("scaled");
  tapa::stream<Nibbles> word("word"), reversed("reversed"), copied("copied");
  tapa::task()
      .invoke(ReadWord, words, word)
      .invoke(Reverse, word, reversed)
      .invoke(Widen, reversed, copied, wide)
      .invoke(WriteWord, copied, words)
      .invoke(Load, first, raw, n)
      .invoke(Double, raw, scaled, n)
      .invoke(Store, scaled, first, n)
      .invoke(Scale, src, dst, n, 1, 1)
      .invoke(Halves, src, dst, n);
}
