#include "tapa/base/directives.inc"

#if !defined(TAPA_TARGET_AIE_)
private:
enum class Action { Read, WaitRead, Peek, Inspect, Open };

// Visit the sampled token once. On a miss, return false for a try call
// or a default payload for a value read. Leave destinations untouched.
template <typename Result = bool, typename Visit>
Result poll(Action action, Visit visit) const {
  TAPA_PRAGMA(HLS inline)
  const bool consume = action != Action::Peek && action != Action::Inspect;
#if defined(TAPA_HOST_STREAM_)
  while (empty()) {
    if (action != Action::WaitRead) return internal::initial_slot<Result>();
    this->get_queue().check_wait(/*reads=*/true);
  }
  auto& queue = this->get_queue();
  auto elem = consume ? queue.pop() : queue.front();
  if (elem.eot && action != Action::Inspect && action != Action::Open) {
    LOG(FATAL) << "channel '" << this->get_name() << "' "
               << (consume ? "read" : "peeked") << " when closed";
  }
#else
  // Vitis HLS requires an uninitialized packed burst before read_nb.
  Token elem;
  if (!read_token(elem, consume)) return internal::initial_slot<Result>();
#endif
  return visit(elem);
}

// Publish neither flag until the poll completes, including any host yield.
T read_value(Action action, bool* success = nullptr,
             bool* eot = nullptr) const {
  TAPA_PRAGMA(HLS inline)
  bool found = false, marker = false;
  auto value = poll<T>(action, [&](const auto& elem) -> T {
    found = true;
    marker = elem.eot;
    return elem.val;
  });
  if (success) *success = found;
  if (eot) *eot = marker;
  return value;
}

bool try_data(T& value, Action action) const {
  TAPA_PRAGMA(HLS inline)
  return poll(action, [&](auto& elem) {
    value = elem.val;
    return true;
  });
}

public:
/// Reports whether the next token is EoT if one is available.
bool try_eot(bool& is_eot) const {
  TAPA_PRAGMA(HLS inline)
  return poll(Action::Inspect, [&](auto& elem) {
    is_eot = elem.eot;
    return true;
  });
}

/// Peeks at one non-EoT token if available.
bool try_peek(T& value) const {
  TAPA_PRAGMA(HLS inline)
  return try_data(value, Action::Peek);
}

/// Consumes one non-EoT token if available.
bool try_read(T& value) {
  TAPA_PRAGMA(HLS inline)
  return try_data(value, Action::Read);
}

/// Non-blocking consume of an EoT token.
bool try_open() {
  TAPA_PRAGMA(HLS inline)
  return poll(Action::Open, [&](auto& elem) {
#if defined(TAPA_HOST_STREAM_)
    if (!elem.eot) {
      LOG(FATAL) << "channel '" << this->get_name()
                 << "' opened when not closed";
    }
#else
    assert(elem.eot);
#endif
    return true;
  });
}

/// Returns the next token and both flags, without consuming it.
T peek(bool& success, bool& eot) const {
  TAPA_PRAGMA(HLS inline)
  return read_value(Action::Inspect, &success, &eot);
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
  return read_value(Action::Peek, &is_success);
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
  return read_value(Action::Read, &is_success);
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
