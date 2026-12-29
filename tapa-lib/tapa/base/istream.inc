#include "tapa/base/directives.inc"

#if !defined(TAPA_TARGET_AIE_)
private:
// Poll a token once. A miss leaves the destination unchanged.
bool try_data(Slot& value, bool consume) const {
  TAPA_PRAGMA(HLS inline)
#if defined(TAPA_HOST_STREAM_)
  if (empty()) return false;
  auto& queue = this->get_queue();
  auto elem = consume ? queue.pop() : queue.front();
  if (elem.eot) {
    LOG(FATAL) << "channel '" << this->get_name() << "' "
               << (consume ? "read" : "peeked") << " when closed";
  }
#else
  // Vitis HLS rejects a zero-initialized packed burst. read_nb supplies
  // the whole token on success.
  Token elem;
  if (!(consume ? _.read_nb(elem) : peek_token(elem))) return false;
#endif
  value = elem.val;
  return true;
}

public:
/// Reports whether the next token is EoT if one is available.
bool try_eot(bool& is_eot) const {
  TAPA_PRAGMA(HLS inline)
#if defined(TAPA_HOST_STREAM_)
  if (empty()) return false;
  is_eot = this->get_queue().front().eot;
#else
  Token elem;
  if (!peek_token(elem)) return false;
  is_eot = elem.eot;
#endif
  return true;
}

/// Peeks at one non-EoT token if available.
bool try_peek(T& value) const {
  TAPA_PRAGMA(HLS inline)
  return try_data(value, /*consume=*/false);
}

/// Consumes one non-EoT token if available.
bool try_read(T& value) {
  TAPA_PRAGMA(HLS inline)
  return try_data(value, /*consume=*/true);
}

/// Non-blocking consume of an EoT token.
bool try_open() {
  TAPA_PRAGMA(HLS inline)
#if defined(TAPA_HOST_STREAM_)
  if (empty()) return false;
  if (!this->get_queue().pop().eot) {
    LOG(FATAL) << "channel '" << this->get_name() << "' opened when not closed";
  }
#else
  Token elem;
  if (!_.read_nb(elem)) return false;
  assert(elem.eot);
#endif
  return true;
}

/// Returns the next token and both flags, without consuming it.
T peek(bool& success, bool& eot) const {
  TAPA_PRAGMA(HLS inline)
#if defined(TAPA_HOST_STREAM_)
  success = !empty();
#else
  Token elem;
  success = peek_token(elem);
#endif
  if (!success) {
    eot = false;
    return internal::initial_slot<T, Slot>();
  }
#if defined(TAPA_HOST_STREAM_)
  auto elem = this->get_queue().front();
#endif
  eot = elem.eot;
  return elem.val;
}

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
  auto val = internal::initial_slot<T, Slot>();
  is_success = try_data(val, /*consume=*/false);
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
  auto val = internal::initial_slot<T, Slot>();
  is_success = try_data(val, /*consume=*/true);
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
