#include "scalar.h"

enum class Pattern : uint64_t { kHigh = 0x8000000000000042ULL };
enum class Delta : int8_t { kNegative = -127 };
enum class Enable : bool { kOn = true };

void Echo(tapa::mmap<uint64_t> result, tapa::u<80> a, int b, tapa::u<12> c,
          long long m_axi_result_ARADDR, tapa::i<12> e, tapa::i<80> f,
          uint64_t m_axi_result_RDATA, Pattern pattern, Delta delta,
          Enable enable) {
  result[0] = a(63, 0);
  result[1] = a(79, 64);
  result[2] = b;
  result[3] = c;
  result[4] = m_axi_result_ARADDR;
  result[5] = e;
  result[6] = f(63, 0);
  result[7] = f(79, 64);
  result[8] = m_axi_result_RDATA;
  result[9] = static_cast<uint64_t>(pattern);
  result[10] = static_cast<uint64_t>(delta);
  result[11] = static_cast<uint64_t>(enable);
}

void ScalarWidth(tapa::mmap<uint64_t> result, tapa::u<80> a, int b,
                 tapa::u<12> c, long long d, tapa::i<12> e, tapa::i<80> f,
                 uint64_t g) {
  constexpr Pattern pattern = Pattern::kHigh;
  tapa::task().invoke(Echo, result, a, b, c, d, e, f, g, pattern,
                      Delta::kNegative, Enable::kOn);
}
