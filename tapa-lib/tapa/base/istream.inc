// Adapters for the host and HLS read primitives. Discarding a success flag
// still performs exactly one nonblocking operation with the same default.
#if defined(TAPA_TARGET_XILINX_HLS_)
#define TAPA_STREAM_INLINE _Pragma("HLS inline")
#else
#define TAPA_STREAM_INLINE
#endif

/// Returns whether the next token is EoT and reports its availability.
bool eot(bool& is_success) const {
  TAPA_STREAM_INLINE
  bool eot = false;
  is_success = try_eot(eot);
  return eot;
}

/// Returns next token value and sets @p is_success (non-blocking, non-EoT).
T peek(bool& is_success) const {
  TAPA_STREAM_INLINE
  T val{};
  is_success = try_peek(val);
  return val;
}

/// Returns next token value or @c T() if empty (non-blocking, non-EoT).
T peek(std::nullptr_t) const {
  TAPA_STREAM_INLINE
  bool ignored;
  return peek(ignored);
}

/// Reads into @p value and returns @c *this, blocking until data arrives.
auto operator>>(T& value) -> decltype(*this) {
  TAPA_STREAM_INLINE
  value = read();
  return *this;
}

/// Reads without blocking and reports success in @p is_success.
T read(bool& is_success) {
  TAPA_STREAM_INLINE
  T val{};
  is_success = try_read(val);
  return val;
}

/// Reads without blocking and returns @c T() if empty.
T read(std::nullptr_t) {
  TAPA_STREAM_INLINE
  bool ignored;
  return read(ignored);
}

#undef TAPA_STREAM_INLINE
