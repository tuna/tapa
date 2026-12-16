#include "scalar.h"

enum class Pattern : uint64_t { kHigh = 0x8000000000000042ULL };
enum class Delta : int8_t { kNegative = -127 };
enum class Enable : bool { kOn = true };

// The memory address, a keyword and two AXI pins all compete with scalars.
void Echo(tapa::mmap<uint64_t> edge_r, tapa::u<80> EDGE, int edge,
          tapa::u<12> edge_r_r, long long m_axi_edge_r_ARADDR, tapa::i<12> e,
          tapa::i<80> f, uint64_t m_axi_edge_r_RDATA, Pattern pattern,
          Delta delta, Enable enable) {
  edge_r[0] = EDGE(63, 0);
  edge_r[1] = EDGE(79, 64);
  edge_r[2] = edge;
  edge_r[3] = edge_r_r;
  edge_r[4] = m_axi_edge_r_ARADDR;
  edge_r[5] = e;
  edge_r[6] = f(63, 0);
  edge_r[7] = f(79, 64);
  edge_r[8] = m_axi_edge_r_RDATA;
  edge_r[9] = static_cast<uint64_t>(pattern);
  edge_r[10] = static_cast<uint64_t>(delta);
  edge_r[11] = static_cast<uint64_t>(enable);
}

void ScalarWidth(tapa::mmap<uint64_t> result, tapa::u<80> a, int b,
                 tapa::u<12> c, long long d, tapa::i<12> e, tapa::i<80> f,
                 uint64_t g) {
  constexpr Pattern pattern = Pattern::kHigh;
  tapa::task().invoke(Echo, result, a, b, c, d, e, f, g, pattern,
                      Delta::kNegative, Enable::kOn);
}
