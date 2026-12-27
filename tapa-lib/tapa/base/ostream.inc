#include "tapa/base/directives.inc"

#ifdef TAPA_TARGET_AIE_
TAPA_FUNC bool try_write(const T& value) {
  write(value);
  return true;
}
#endif

/// Blocking write of @p value; returns @c *this.
TAPA_FUNC auto operator<<(const T& value) -> decltype(*this) {
  TAPA_PRAGMA(HLS inline)
  write(value);
  return *this;
}

/// Blocking write of @p n values of @c U from @p src, lined up with the
/// elements byte for byte (see `internal::bulk_layout`).
template <typename U>
TAPA_FUNC void write(const U* src, int n) {
  TAPA_PRAGMA(HLS inline)
#if defined(TAPA_HOST_STREAM_)
  internal::check_bulk_count<T, U>(n);
#elif defined(TAPA_AIE_FRAME_)
  if (cursor_->copy_values(src, n)) return;
#endif
  internal::bulk_transfer</*Write=*/true, T, U>(*this, src, n);
}

#undef TAPA_FUNC
#undef TAPA_PRAGMA
