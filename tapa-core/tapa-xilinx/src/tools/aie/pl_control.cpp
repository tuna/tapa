#include "ap_axi_sdata.h"
#include "ap_int.h"
#include "hls_stream.h"
#if __has_include("ap_utils.h")
#include "ap_utils.h"
#else
#include "etc/ap_utils.h"
#endif

// `kTiles`, and per controlled tile `kTileKeys[i]` ((column << 16) | row),
// `kTilePackets[i]`, the packet id aiecompiler routes to that tile's packet
// controller, and `kTileReturns[i]`, the one it answers a read on; then
// `kResetSteps` (tile, address, value) triples `kReset`, which restart a
// run-forever graph's buffers, each a read where the tile's bit 31 is set.
// Generated for each design (`pl_control::compile`).
#include "pl_control_tiles.h"

namespace {

using Packet = ap_axiu<32, 0, 0, 0>;

// An AIE1 core's control register: bit 1 resets the core, bit 0 enables it.
constexpr unsigned kCoreControl = 0x32000;
constexpr unsigned kCoreReset = 2;

ap_uint<32> with_odd_parity(ap_uint<32> value) {
#pragma HLS inline
  value[31] = !value(30, 0).xor_reduce();
  return value;
}

// Send one packet to the tile at this index. Writes take three beats.
// Lock reads end on the control word and return a header and one word.
void send_control(hls::stream<Packet>& output, int tile, ap_uint<32> address,
                  ap_uint<32> value, bool read) {
#pragma HLS inline
  const ap_uint<32> id = kTilePackets[tile];
  const ap_uint<32> ret = read ? kTileReturns[tile] : ap_uint<32>(0);
  Packet packet;
  packet.keep = -1;
  packet.last = 0;
  packet.data = with_odd_parity((id & 0x1f) | (0x1f << 16) | (0x7f << 21));
  output.write(packet);
  packet.data = with_odd_parity(
      (address & 0x3ffff) | (ap_uint<32>(read) << 20) | ((ret & 0x1f) << 24));
  packet.last = read;
  output.write(packet);
  if (!read) {
    packet.data = value;
    packet.last = 1;
    output.write(packet);
  }
}

// Writes `value` to `address` of the tile keyed `tile`, or reads `address`
// when `read` is set.
void access(hls::stream<Packet>& output, hls::stream<ap_uint<32>>& response,
            ap_uint<32> tile, ap_uint<32> address, ap_uint<32> value,
            bool read) {
  for (int i = 0; i < kTiles; ++i) {
#pragma HLS pipeline off
    if (kTileKeys[i] != tile) continue;
    if (read) {
      // The writes and wait belong in the same branch. Otherwise HLS can
      // block on a response before the AI Engine sees the complete request.
      send_control(output, i, address, 0, true);
      ap_wait();
      response.read();
      response.read();
    } else {
      send_control(output, i, address, value, false);
    }
  }
}

}  // namespace

// With `reset` set, the graph restarts first: its cores are reset, then
// `kReset` restarts its buffers. Then `program[0]` counts the words after
// it: (tile, address, value) triples, each written to the named tile only.
// The host names controlled tiles only. The program is copied in chunks of
// whole triples, so its length is bounded only by the 32-bit count.
// `response` carries the tiles' answers as bare words: an AI Engine stream
// has no TKEEP or TSTRB, which `ap_axiu` would add and which `v++ --link`
// would bridge with a converter whose AI Engine clock it leaves unconnected.
extern "C" void tapa_aie_pl_control(hls::stream<Packet>& output,
                                    ap_uint<32>* program, ap_uint<32> reset,
                                    hls::stream<ap_uint<32>>& response) {
#pragma HLS interface axis port = output
#pragma HLS interface m_axi port = program offset = slave bundle = gmem
#pragma HLS interface s_axilite port = program bundle = control
#pragma HLS interface s_axilite port = reset bundle = control
#pragma HLS interface axis port = response
#pragma HLS interface s_axilite port = return bundle = control

  if (reset != 0) {
    for (int i = 0; i < kTiles; ++i) {
#pragma HLS pipeline II = 3
      send_control(output, i, kCoreControl, kCoreReset, false);
    }
    for (int i = 0; i < kTiles; ++i) {
#pragma HLS pipeline II = 3
      send_control(output, i, kCoreControl, 0, false);
    }
    // One step at a time: a read waits for its answer before the next
    // step's request.
    for (int step = 0; step < kResetSteps; ++step) {
#pragma HLS pipeline off
      const ap_uint<32> tile = kReset[step][0];
      access(output, response, tile & 0x7fffffff, kReset[step][1],
             kReset[step][2], tile[31]);
    }
  }

  constexpr int kChunk = 1023;
  ap_uint<32> commands[kChunk];
  const ap_uint<33> words = program[0];
  for (ap_uint<33> base = 0; base < words; base += kChunk) {
    const ap_uint<33> left = words - base;
    const ap_uint<11> count = left < kChunk ? left : ap_uint<33>(kChunk);
    for (ap_uint<11> i = 0; i < kChunk; ++i) {
#pragma HLS pipeline II = 1
      if (i < count) commands[i] = program[base + i + 1];
    }
    for (ap_uint<11> pc = 0; pc + 2 < count; pc += 3) {
      access(output, response, commands[pc], commands[pc + 1], commands[pc + 2],
             false);
    }
  }
}
