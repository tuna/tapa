#pragma once

#include <array>
#include <cstdint>

#include "tapa/base/mmap.h"
#include "tapa/base/util.h"

// The PL movers that serve an AI Engine task's async_mmap. TAPA instantiates
// one per direction a port uses, bound to the memory the port is bound to;
// the AI Engine task's requests and data reach them over PLIO. The same code
// runs in software when the AI Engine side is simulated.
#if defined(TAPA_TARGET_XILINX_HLS_)
#define TAPA_MOVER_PIPELINE _Pragma("HLS pipeline II = 1")
#else
#define TAPA_MOVER_PIPELINE
#endif

namespace tapa {
namespace internal {

// Forwards each read request to `mem` and its data back, in request order,
// until the end request, then returns once the data already requested has
// gone out.
template <typename T>
void serve_reads(tapa::async_mmap<T>& mem, tapa::istream<burst>& requests,
                 tapa::ostream<T>& data) {
  // Two counters, not one difference, so neither update waits on the other.
  int64_t requested = 0;  // elements requested
  int64_t sent = 0;       // elements sent back
  bool ending = false;
  for (;;) {
    TAPA_MOVER_PIPELINE
    // Decided on the last iteration's state, off this iteration's path.
    if (ending && sent == requested) break;
    burst request;
    if (!ending && !mem.read_addr.full() && requests.try_read(request)) {
      if (ends_requests(request)) {
        ending = true;
      } else {
        mem.read_addr.write(request);
        requested += request.n;
      }
    }
    T value;
    if (!data.full() && mem.read_data.try_read(value)) {
      data.write(value);
      ++sent;
    }
  }
}

// The write responses of a body that never reads them.
struct no_responses {
  bool full() const { return false; }
  void write(uint32_t) {}
};

// Forwards each write request, read from `requests` with its data right
// behind it (one channel, since a kernel has two output stream ports), and
// every response, until the end request; then returns once every element
// written is acknowledged. The narrower of a header and an element takes a
// single beat. Assemble the wider one across iterations to keep draining
// responses even when the request stream stalls in the middle of a value.
template <typename T, typename Responses>
void forward_writes(tapa::async_mmap<T>& mem,
                    tapa::istream<write_beat<T>>& requests,
                    Responses& responses) {
  using beat = write_beat<T>;
  constexpr int kHeader = sizeof(burst) / sizeof(beat);
  constexpr int kData = sizeof(T) / sizeof(beat);
  std::array<beat, kHeader> header;
  std::array<beat, kData> data;
  int part = 0;           // beats of the current header or element
  int64_t left = 0;       // elements of data still to come for it
  int64_t requested = 0;  // elements requested
  int64_t acked = 0;      // elements the memory acknowledged
  uint16_t pending = 0;   // count from the last response, up to 256
  bool ending = false;
  for (bool done = false; !done;) {
    TAPA_MOVER_PIPELINE
    // Keep the 64-bit comparison off the FIFO enables.
    done = ending && acked == requested;
    beat value;
    if (!ending && !mem.write_addr.full() && !mem.write_data.full() &&
        requests.try_read(value)) {
      if (left > 0) {
        // Fixed indices let HLS shift in a beat each cycle. A write at
        // data[part] can infer a RAM that stalls the whole loop.
        for (int i = 1; i < kData; ++i) data[i - 1] = data[i];
        data[kData - 1] = value;
        if (++part == kData) {
          part = 0;
          mem.write_data.write(::tapa::bit_cast<T>(data));
          --left;
        }
      } else {
        header[part] = value;
        if (++part == kHeader) {
          part = 0;
          const burst request = ::tapa::bit_cast<burst>(header);
          if (ends_requests(request)) {
            ending = true;
          } else {
            mem.write_addr.write(request);
            left = request.n;
            requested += request.n;
          }
        }
      }
    }
    // Forward immediately, then add the decoded length next cycle.
    acked += pending;
    pending = 0;
    uint8_t ack;
    if (!responses.full() && mem.write_resp.try_read(ack)) {
      responses.write(ack);
      pending = uint16_t{ack} + 1;
    }
  }
}

template <typename T>
void serve_writes(tapa::async_mmap<T>& mem,
                  tapa::istream<write_beat<T>>& requests,
                  tapa::ostream<uint32_t>& responses) {
  forward_writes(mem, requests, responses);
}

template <typename T>
void serve_writes(tapa::async_mmap<T>& mem,
                  tapa::istream<write_beat<T>>& requests) {
  no_responses responses;
  forward_writes(mem, requests, responses);
}

}  // namespace internal
}  // namespace tapa

// Expansion already happened above; nothing downstream should see these.
#undef TAPA_MOVER_PIPELINE
