#pragma once

#include <cstdint>
#include <tuple>

#include <adf.h>

#include "tapa/aie/stream.h"
#include "tapa/base/mmap.h"

// An AI Engine task's async_mmap, served from the PL by movers (see
// `tapa/base/mover.h`) over ADF stream ports: reads take a request port and a
// data port; writes take one port, a kernel having only two output stream
// ports, so a write request's data follows it on that port before the next
// write request, plus a response port when the body reads `write_resp`. As on
// AI Engine streams, every operation blocks: `full()` is always false and
// `try_*` report success once the transfer completes, so a body requests
// ahead of the data it then reads instead of polling.

namespace tapa {
namespace internal {
namespace aie {

// A request channel; its port is null when the body never names it.
class request_ostream {
  using index_arg = int64_t;

 public:
  explicit request_ostream(output_stream<int32>* port) : port_(port) {}

  bool full() const { return false; }
  TAPA_AIE_INLINE void write(const burst& value) {
    tapa::ostream<burst>{port_}.write(value);
  }
  TAPA_AIE_INLINE bool try_write(const burst& value) {
    return tapa::ostream<burst>{port_}.try_write(value);
  }

#include "tapa/base/request.inc"

  // Tells the mover the body has returned.
  void end() {
    if (port_ != nullptr) write(end_of_requests());
  }

 private:
  output_stream<int32>* port_;
};

// The write response channel: each 32-bit word is one acknowledgement.
class response_istream {
 public:
  explicit response_istream(input_stream<int32>* port) : port_(port) {}

  TAPA_AIE_INLINE uint8_t read() { return uint8_t(readincr(port_)); }
  TAPA_AIE_INLINE bool try_read(uint8_t& value) {
    value = read();
    return true;
  }
  TAPA_AIE_INLINE response_istream& operator>>(uint8_t& value) {
    value = read();
    return *this;
  }

 private:
  input_stream<int32>* port_;
};

}  // namespace aie
}  // namespace internal

template <typename T>
struct async_mmap {
  using addr_t = int64_t;
  using resp_t = uint8_t;

  // Each active channel has one ADF port. A missing port is null.
  explicit async_mmap(output_stream<int32>* requests, input_stream<int32>* data,
                      output_stream<int32>* writes,
                      input_stream<int32>* replies)
      : read_addr(requests),
        read_data(data),
        write_addr(writes),
        write_data(writes),
        write_resp(replies) {
    if constexpr (internal::aie::kDistinctLayouts<T>)
      read_data.memory_ = write_data.memory_ = true;
  }

  internal::aie::request_ostream read_addr;
  istream<T> read_data;
  internal::aie::request_ostream write_addr;
  ostream<T> write_data;
  internal::aie::response_istream write_resp;
};

namespace aie {

template <typename T>
struct arg<tapa::async_mmap<T>&> {
  tapa::async_mmap<T> value;
  template <typename... Ports>
  explicit arg(std::tuple<Ports...> ports)
      : value(std::make_from_tuple<tapa::async_mmap<T>>(ports)) {}
  // The holder is a temporary of the invoke's full expression, so the end
  // requests go out once the task has returned.
  ~arg() {
    value.read_addr.end();
    value.write_addr.end();
  }
  TAPA_AIE_INLINE tapa::async_mmap<T>& get() { return value; }
};

}  // namespace aie
}  // namespace tapa
