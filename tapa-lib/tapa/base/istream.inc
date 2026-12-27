#include "tapa/base/directives.inc"

#if !defined(TAPA_TARGET_AIE_)
// Host and HLS only. Discarding a success flag still performs exactly one
// nonblocking operation with the same default.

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
#else
TAPA_FUNC bool try_read(T& value) {
  value = read();
  return true;
}
#endif

/// Reads into @p value and returns @c *this, blocking until data arrives.
TAPA_FUNC auto operator>>(T& value) -> decltype(*this) {
  TAPA_PRAGMA(HLS inline)
  value = read();
  return *this;
}

/// Blocking read of @p n values of @c U into @p dst, lined up with the
/// elements byte for byte (see `internal::bulk_layout`).
template <typename U>
TAPA_FUNC void read(U* dst, int n) {
  TAPA_PRAGMA(HLS inline)
#if defined(TAPA_HOST_STREAM_)
  internal::check_bulk_count<T, U>(n);
#elif defined(TAPA_AIE_FRAME_)
  if (cursor_->copy_values(dst, n)) return;
#endif
  internal::bulk_transfer</*Write=*/false, T, U>(*this, dst, n);
}

#undef TAPA_FUNC
#undef TAPA_PRAGMA
