// Each async_mmap address port implements writes of bursts. A scalar
// index requests exactly one element, including on a nonblocking write.
#include "tapa/base/directives.inc"

TAPA_FUNC bool try_write(index_arg index) {
  TAPA_PRAGMA(HLS inline)
  return try_write(burst{index, 1});
}
TAPA_FUNC void write(index_arg index) {
  TAPA_PRAGMA(HLS inline)
  write(burst{index, 1});
}
TAPA_FUNC auto operator<<(const burst& value) -> decltype(*this) {
  TAPA_PRAGMA(HLS inline)
  write(value);
  return *this;
}
TAPA_FUNC auto operator<<(index_arg index) -> decltype(*this) {
  TAPA_PRAGMA(HLS inline)
  write(index);
  return *this;
}

#undef TAPA_FUNC
#undef TAPA_PRAGMA
