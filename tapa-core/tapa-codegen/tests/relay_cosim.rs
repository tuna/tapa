//! Verilator cosim: the `relay_station` primitive must be functionally
//! equivalent to a plain FIFO — it may add latency, but under heavy
//! backpressure (delayed `full_n`) it must neither drop nor reorder data.
//!
//! The RAM wrap test uses Icarus with its default expression sizing.
//! Simulator tests skip when their tool is missing from `PATH`.

mod common;

use common::verilator::{asset_source, run_fifo_cosim};

/// C++ driver: write as fast as `full_n` allows, read one cycle in three (so
/// the buffer fills and the grace period is exercised), and assert every
/// written value comes back exactly once, in order. Exits non-zero on mismatch.
const SCENARIO: &str = r#"
    for (int i = 0; i < 16; i++) posedge();
    dut.reset = 0;
    dut.eval();

    // Fill without reads until registered backpressure reaches the producer,
    // hold that full state, then drain. The Tail must accept in-flight
    // writes after it lowers ready, for both SRL and RAM storage.
    const int FILL_LIMIT = 512;
    int filled = 0;
    while (filled < FILL_LIMIT && dut.if_full_n) {
        dut.if_write = 1;
        dut.if_din = (unsigned)filled;
        dut.if_read = 0;
        dut.eval();
        posedge();
        filled++;
    }
    dut.if_write = 0;
    dut.eval();
    if (filled == 0 || filled == FILL_LIMIT || dut.if_full_n) {
        printf("FAIL: backpressure did not stop the deterministic fill (%d)\n", filled);
        return 10;
    }
    check(dut.if_empty_n, "filled relay reported empty", 11);
    const unsigned held_dout = (unsigned)dut.if_dout;
    for (int i = 0; i < 32; i++) {
        check(!dut.if_full_n && dut.if_empty_n && (unsigned)dut.if_dout == held_dout,
              "full relay was not stable under prolonged backpressure", 12);
        posedge();
    }

    std::vector<unsigned> fill_got;
    for (long cyc = 0; cyc < 20000 && (int)fill_got.size() < filled; cyc++) {
        int do_read = dut.if_empty_n;
        dut.if_read = do_read;
        dut.eval();
        if (do_read) fill_got.push_back((unsigned)dut.if_dout);
        posedge();
    }
    if ((int)fill_got.size() != filled) {
        printf("FAIL: drained %d of %d deterministically filled items\n",
               (int)fill_got.size(), filled);
        return 13;
    }
    for (int i = 0; i < filled; i++) {
        if (fill_got[i] != (unsigned)i) {
            printf("FAIL: fill_got[%d]=%u expected %d\n", i, fill_got[i], i);
            return 14;
        }
    }

    // Start the long mixed-traffic phase from an independently empty state.
    dut.if_read = 0;
    dut.reset = 1;
    for (int i = 0; i < 16; i++) posedge();
    dut.reset = 0;
    dut.eval();

    const int N = 500;
    const auto traffic = [](int cycle) { return std::make_pair(true, cycle % 3 == 0); };
    if (int error = check_relay(dut, posedge, N, traffic)) return error;
    printf("PASS: %d items relayed in order under backpressure\n", N);
"#;

#[test]
fn srl_tail_address_is_retimed_and_fanout_limited() {
    let source = String::from_utf8(asset_source("fifo_srl.v")).expect("SRL RTL is UTF-8");
    assert!(source.contains("(* max_fanout = 128 *) reg [REAL_ADDR_WIDTH - 1:0] shiftReg_addr;"));
    assert!(source.contains("shiftReg_addr <= mOutPtrMinusOne[REAL_ADDR_WIDTH]"));
    assert!(source.contains("shiftReg_addr <= mOutPtrPlusOne[REAL_ADDR_WIDTH]"));
    assert!(!source.contains("assign shiftReg_addr = mOutPtr[REAL_ADDR_WIDTH]"));
}

#[test]
fn relay_station_is_functionally_a_fifo() {
    // The last case crosses the block RAM threshold with a non-power-of-two
    // depth. Its physical capacity exceeds the advertised ready threshold.
    for (level, depth) in [(2, 2), (8, 2), (8, 111)] {
        run_fifo_cosim(
            "relay_station",
            &[("LEVEL", level), ("DEPTH", depth)],
            SCENARIO,
        );
    }
}

/// Unsized parameter arithmetic can widen the subtraction at a power
/// of two. A producer must stall before overwriting any unread word.
#[test]
fn power_of_two_ram_fifo_stalls_and_drains_in_order() {
    let bench = r#"
module tb;
  reg clk = 0, reset = 1, fill = 1;
  reg [15:0] sent = 0, got = 0;
  wire ready, valid;
  wire [15:0] data;
  fifo #(.DATA_WIDTH(16), .ADDR_WIDTH(7), .DEPTH(128)) dut (
    clk, reset, ready, 1'b1, fill && ready, sent, valid, 1'b1, !fill && valid, data
  );
  always #1 clk = !clk;
  always @(posedge clk) if (!reset) begin
    if (fill && ready) sent <= sent + 1;
    if (!fill && valid) begin
      if (data !== got) $fatal(1, "expected %d, read %d", got, data);
      got <= got + 1;
    end
  end
  initial begin
    repeat (2) @(negedge clk);
    reset = 0;
    repeat (160) @(negedge clk);
    if (ready !== 0 || sent < 128) $fatal(1, "wrong fill count %d", sent);
    fill = 0;
    repeat (160) @(negedge clk);
    if (valid !== 0 || got !== sent) $fatal(1, "read %d of %d", got, sent);
    $finish;
  end
endmodule
"#;
    common::run_iverilog("RAM wrap", bench);
}
