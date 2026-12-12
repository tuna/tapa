// Behavior smoke test for the AXIS <-> stream adapters. The clock is driven
// here rather than in SystemVerilog so the verilated model needs no delay
// controls, and therefore no C++20 coroutine support to build.

#include <cstdio>
#include <cstdlib>
#include <memory>

#include <verilated.h>

#include "Vtb.h"

namespace {

std::unique_ptr<Vtb> top;
int failures = 0;
constexpr unsigned kEot = 1u << TEST_DATA_WIDTH;
constexpr unsigned kBeats =
    (TEST_DATA_WIDTH + TEST_AXIS_WIDTH - 1) / TEST_AXIS_WIDTH;
constexpr unsigned kMask = (1u << TEST_AXIS_WIDTH) - 1;
constexpr unsigned kPadding = kMask & ~(kEot - 1);

void check(bool cond, const char* msg) {
  if (!cond) {
    std::fprintf(stderr, "FAIL: %s\n", msg);
    ++failures;
  }
}

// Settle combinational logic against the inputs driven so far.
void settle() { top->eval(); }

// One clock cycle, returning with the clock low so the next stimulus is
// applied well before the following rising edge.
void tick() {
  top->clk = 1;
  top->eval();
  top->clk = 0;
  top->eval();
}

}  // namespace

int main(int argc, char** argv) {
  Verilated::commandArgs(argc, argv);
  top = std::make_unique<Vtb>();

  top->clk = 0;
  top->reset = 1;
  top->s_axis_tdata = 0;
  top->s_axis_tvalid = 0;
  top->s_axis_tlast = 0;
  top->m_stream_read = 0;
  top->s_stream_din = 0;
  top->s_stream_write = 0;
  top->m_axis_tready = 0;
  settle();
  tick();
  tick();
  top->reset = 0;

  // stream -> AXIS: a write is visible on the AXIS side one cycle later.
  const unsigned word = 0x432155 & (kEot - 1);
  top->s_stream_din = kEot | word;
  top->s_stream_write = 1;
  top->m_axis_tready = 0;
  settle();
  check(top->m_axis_tvalid == 0, "stream_to_axis is registered");

  tick();
  top->s_stream_write = 0;
  check(top->m_axis_tvalid, "first beat is visible after one cycle");
  for (unsigned i = 0; i < kBeats; ++i) {
    top->m_axis_tready = 0;
    for (int stall = 0; stall < 4; ++stall) {
      tick();
      check(
          top->m_axis_tvalid && top->m_axis_tlast == (i + 1 == kBeats) &&
              top->m_axis_tdata == ((word >> (i * TEST_AXIS_WIDTH)) & kMask),
          "AXIS holds each beat under backpressure with TLAST only at the end");
    }
    top->m_axis_tready = 1;
    tick();
  }
  check(top->m_axis_tvalid == 0, "stream_to_axis drained");

  // AXIS -> stream: only a complete token is visible, even across stalls.
  const unsigned reply = 0xabcd11 & (kEot - 1);
  for (unsigned i = 0; i < kBeats; ++i) {
    top->s_axis_tdata = kPadding | ((reply >> (i * TEST_AXIS_WIDTH)) & kMask);
    top->s_axis_tlast = i + 1 == kBeats;
    top->s_axis_tvalid = 0;
    tick();
    top->s_axis_tvalid = 1;
    settle();
    check(!top->m_stream_empty_n, "partial element is not readable");
    tick();
  }
  top->s_axis_tvalid = 0;
  check(top->m_stream_empty_n && top->m_stream_dout == (kEot | reply),
        "axis_to_stream complete element visible");
  for (int i = 0; i < 4; ++i) {
    tick();
    check(top->m_stream_empty_n && top->m_stream_dout == (kEot | reply),
          "FIFO holds the unpadded payload under backpressure");
  }

  top->m_stream_read = 1;
  tick();
  check(top->m_stream_empty_n == 0, "axis_to_stream drained");

  top->final();
  // Destroy the model here: at static-destruction time Verilator's global
  // context is already gone, and ~Vtb would abort reaching for it.
  top.reset();
  if (failures != 0) {
    std::fprintf(stderr, "%d check(s) failed\n", failures);
    return EXIT_FAILURE;
  }
  std::puts("PASS");
  return EXIT_SUCCESS;
}
