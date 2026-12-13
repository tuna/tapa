#include "element.h"

template <typename T>
void Load(tapa::mmap<T> mem, int n, tapa::ostream<T>& out) {
  for (int i = 0; i < n; ++i) out.write(mem[i]);
}

[[tapa::target("aie")]]
void PairAdd(tapa::istream<Pair>& a, tapa::istream<Pair>& b,
             tapa::ostream<Pair>& c, int n) {
  for (int i = 0; i < n; ++i) {
    const Pair x = a.read();
    const Pair y = b.read();
    c.write({x.x + y.x, x.y + y.y});
  }
}

[[tapa::target("aie")]]
void VecAdd(tapa::istream<Vec3>& a, tapa::istream<Vec3>& b,
            tapa::ostream<Vec3>& c, int n) {
  for (int i = 0; i < n; ++i) {
    const Vec3 x = a.read();
    const Vec3 y = b.read();
    Vec3 sum = x + y;
    sum[2] = x[2] - y[2];
    c.write(sum);
  }
}

[[tapa::target("aie")]]
void Pack(tapa::istream<Samples>& in, tapa::ostream<Packed>& out, int n) {
  for (int i = 0; i < n; ++i) {
    const auto x = tapa::min(in.read(), uint16_t{0xc123});
    // Duplicate one sample, then rotate and square the upper half.
    auto lo = tapa::truncated<8>(x);
    auto hi = tapa::truncated<8, 16>(x);
    lo[0] = lo[1];
    hi.shift(hi[0]);
    hi *= hi;
    auto words = tapa::bit_cast<Packed>(tapa::cat(lo, hi));
    // The broadcast must use the original lane even after the clamp.
    const auto scaled = words[0] * words;
    words = tapa::max(uint32_t{0x40000000}, words);
    words += scaled;
    out.write(words);
  }
}

template <typename T>
void Store(tapa::istream<T>& in, tapa::mmap<T> mem, int n) {
  for (int i = 0; i < n; ++i) mem[i] = in.read();
}

void Elements(tapa::mmap<Pair> pair_a, tapa::mmap<Pair> pair_b,
              tapa::mmap<Pair> pair_c, tapa::mmap<Vec3> vec_a,
              tapa::mmap<Vec3> vec_b, tapa::mmap<Vec3> vec_c,
              tapa::mmap<Samples> samples, tapa::mmap<Packed> packed, int n) {
  tapa::stream<Pair> pair_a_q("pair_a_q"), pair_b_q("pair_b_q"),
      pair_c_q("pair_c_q");
  tapa::stream<Vec3> vec_a_q("vec_a_q"), vec_b_q("vec_b_q"), vec_c_q("vec_c_q");
  tapa::stream<Samples> samples_q("samples_q");
  tapa::stream<Packed> packed_q("packed_q");
  tapa::task()
      .invoke(Load<Pair>, pair_a, n, pair_a_q)
      .invoke(Load<Pair>, pair_b, n, pair_b_q)
      .invoke(PairAdd, pair_a_q, pair_b_q, pair_c_q, n)
      .invoke(Store<Pair>, pair_c_q, pair_c, n)
      .invoke(Load<Vec3>, vec_a, n, vec_a_q)
      .invoke(Load<Vec3>, vec_b, n, vec_b_q)
      .invoke(VecAdd, vec_a_q, vec_b_q, vec_c_q, n)
      .invoke(Store<Vec3>, vec_c_q, vec_c, n)
      .invoke(Load<Samples>, samples, n, samples_q)
      .invoke(Pack, samples_q, packed_q, n)
      .invoke(Store<Packed>, packed_q, packed, n);
}
