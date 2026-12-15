// Adapters for the host and HLS read primitives. Discarding a success flag
// still performs exactly one nonblocking operation with the same default.
#include "tapa/base/directives.inc"

/// Returns whether the next token is EoT and reports its availability.
bool eot(bool& is_success) const {
  TAPA_PRAGMA(HLS inline)
  bool eot = false;
  is_success = try_eot(eot);
  return eot;
}

/// Returns next token value and sets @p is_success (non-blocking, non-EoT).
T peek(bool& is_success) const {
  TAPA_PRAGMA(HLS inline)
  T val{};
  is_success = try_peek(val);
  return val;
}

/// Returns next token value or @c T() if empty (non-blocking, non-EoT).
T peek(std::nullptr_t) const {
  TAPA_PRAGMA(HLS inline)
  bool ignored;
  return peek(ignored);
}

/// Reads into @p value and returns @c *this, blocking until data arrives.
auto operator>>(T& value) -> decltype(*this) {
  TAPA_PRAGMA(HLS inline)
  value = read();
  return *this;
}

/// Reads without blocking and reports success in @p is_success.
T read(bool& is_success) {
  TAPA_PRAGMA(HLS inline)
  T val{};
  is_success = try_read(val);
  return val;
}

/// Reads without blocking and returns @c T() if empty.
T read(std::nullptr_t) {
  TAPA_PRAGMA(HLS inline)
  bool ignored;
  return read(ignored);
}

#undef TAPA_FUNC
#undef TAPA_PRAGMA
