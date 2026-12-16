// Stage mixes an AI Engine Add with a PL Double. Its unnamed stream
// becomes the PLIO stage_0_mid. A local PL queue already uses that name.
#include "mixed.h"

[[tapa::target("hls")]]
void Load(tapa::mmap<vec4f> mem, int n, tapa::ostream<vec4f>& out) {
  for (int i = 0; i < n; ++i) out.write(mem[i]);
}

// The generated wrapper must preserve the bits of an aliased float RTP.
using Bias = float;
void Add(tapa::istream<vec4f>& a, tapa::istream<vec4f>& b,
         tapa::ostream<vec4f>& c, int n, const Bias bias) {
  [[tapa::pipeline]] for (int i = 0; i < n; ++i)
    c.write(a.read() + b.read() + bias);
}

[[tapa::target("hls")]]
void Double(tapa::istream<vec4f>& in, tapa::ostream<vec4f>& out, int n) {
  for (int i = 0; i < n; ++i) {
    const vec4f x = in.read();
    out.write(x + x);
  }
}

void Stage(tapa::istream<vec4f>& a, tapa::istream<vec4f>& b,
           tapa::ostream<vec4f>& c, int n, float bias) {
  tapa::stream<vec4f> mid;
  tapa::task().invoke(Add, a, b, mid, n, bias).invoke(Double, mid, c, n);
}

[[tapa::target("hls")]]
void Store(tapa::istream<vec4f>& in, tapa::mmap<vec4f> mem, int n) {
  for (int i = 0; i < n; ++i) mem[i] = in.read();
}

[[tapa::target("aie")]]
void Mixed(tapa::mmap<vec4f> a, tapa::mmap<vec4f> b, tapa::mmap<vec4f> c, int n,
           float bias) {
  tapa::stream<vec4f> a_q("lhs");
  tapa::stream<vec4f> b_q("rhs");
  tapa::stream<vec4f> stage_0_mid("c_q");
  tapa::task()
      .invoke(Load, a, n, a_q)
      .invoke(Load, b, n, b_q)
      .invoke(Stage, "stage-0", a_q, b_q, stage_0_mid, n, bias)
      .invoke(Store, stage_0_mid, c, n);
}
