#include "roundtrip.h"

void Load(tapa::mmap<vec16i> src, int n, tapa::ostream<vec16i>& dst) {
  for (int i = 0; i < n; ++i) {
    // Direct lane access must keep the AXI element layout.
    vec16i word;
    [[tapa::unroll]] for (int lane = 0; lane < vec16i::length; ++lane) {
      word[lane] = src[i].get(lane);
    }
    dst.write(word);
  }
}

[[tapa::target("aie")]]
void AddOne(tapa::istream<vec16i>& src, tapa::ostream<vec16i>& dst, int n) {
  [[tapa::pipeline]] for (int i = 0; i < n; ++i) { dst.write(src.read() + 1); }
}

void Double(tapa::istream<vec16i>& src, tapa::ostream<vec16i>& dst, int n) {
  [[tapa::pipeline]] for (int i = 0; i < n; ++i) { dst.write(src.read() * 2); }
}

[[tapa::target("aie")]]
void AddThree(tapa::istream<vec16i>& src, tapa::ostream<vec16i>& dst, int n) {
  [[tapa::pipeline]] for (int i = 0; i < n; ++i) { dst.write(src.read() + 3); }
}

void Store(tapa::istream<vec16i>& src, tapa::mmap<vec16i> dst, int n) {
  for (int i = 0; i < n; ++i) {
    const vec16i word = src.read();
    [[tapa::unroll]] for (int lane = 0; lane < vec16i::length; ++lane) {
      dst[i][lane] = word[lane];
    }
  }
}

void RoundTrip(tapa::mmap<vec16i> src, tapa::mmap<vec16i> dst, int n) {
  tapa::stream<vec16i> src_q("src_q");
  tapa::stream<vec16i> plus_one_q("plus_one_q");
  tapa::stream<vec16i> doubled_q("doubled_q");
  tapa::stream<vec16i> dst_q("dst_q");

  tapa::task()
      .invoke(Load, src, n, src_q)
      .invoke(AddOne, src_q, plus_one_q, n)
      .invoke(Double, plus_one_q, doubled_q, n)
      .invoke(AddThree, doubled_q, dst_q, n)
      .invoke(Store, dst_q, dst, n);
}
