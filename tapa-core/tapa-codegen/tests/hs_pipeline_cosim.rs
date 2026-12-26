//! Verilator cosim for the floorplanned Head/Body/Tail handshake pipeline.
//!
//! In particular this exercises `BODY_LEVEL=0`: adjacent Single and
//! Single-H/Double-V crossings must retain FIFO storage plus the Head and Tail
//! timing cells, rather than becoming a combinational wire.

mod common;

use common::verilator::run_fifo_cosim;

const SCENARIO: &str = r#"
    for (int i = 0; i < 16; i++) posedge();
    dut.reset = 0;
    for (int i = 0; i < 128 && !dut.if_full_n; i++) posedge();
    dut.eval();

    // A one-cycle pulse must spend an edge in Head before it can reach Tail.
    // This catches both a combinational-valid shortcut (visible too early) and
    // a combinational-data shortcut (the pulse later carries the cleared 0).
    const unsigned MARKER = 0x5a5a1234u;
    const auto pulse = [&](unsigned value) {
        dut.if_write = 1;
        dut.if_din = value;
        dut.eval();
        posedge();
        dut.if_write = 0;
        dut.if_din = 0;
        dut.eval();
    };
    check(dut.if_full_n, "pipeline did not become ready after reset", 3);
    pulse(MARKER);
    check(!dut.if_empty_n, "Head valid/data bypassed its register", 4);
    for (int i = 0; i < 100 && !dut.if_empty_n; i++) posedge();
    check(dut.if_empty_n && (unsigned)dut.if_dout == MARKER,
          "Head did not preserve registered valid/data", 5);

    // Head and Body deliberately omit reset to avoid a high-fanout reset net.
    // The reset source holds the resettable Tail long enough for all fixed-
    // latency in-flight state to drain into it. Exercise that contract with
    // traffic active on the assertion edge.
    const auto flush = [&](const char* retained, const char* stalled, int code) {
        for (int i = 0; i < 16; i++) posedge();
        dut.reset = 0;
        dut.eval();
        for (int i = 0; i < 128; i++) {
            check(!dut.if_empty_n, retained, code);
            posedge();
        }
        check(dut.if_full_n, stalled, code + 1);
    };
    dut.reset = 1;
    dut.if_write = 1;
    dut.if_din = 0xdeadbeefu;
    dut.if_read = 1;
    posedge();
    dut.if_write = 0;
    dut.if_din = 0;
    dut.if_read = 0;
    flush("Head retained traffic across reset",
          "pipeline did not become ready after traffic reset", 6);

    // Put an item beyond Head before asserting reset with idle inputs. For
    // nonzero BODY_LEVEL this verifies that the held Tail reset drains every
    // resetless Body valid/data register before the next invocation.
    pulse(0xc001d00du);
    posedge();
    dut.reset = 1;
    flush("Body retained traffic across reset",
          "pipeline did not become ready after in-flight reset", 8);

    const int N = 500;
    uint32_t random_state = 0x31415926u;
    const auto traffic = [&](int) {
        const uint32_t bits = next_random(&random_state);
        return std::make_pair((bits & 3u) != 0u, ((bits >> 8) & 3u) == 0u);
    };
    if (int error = check_relay(dut, posedge, N, traffic)) return error;
    printf("PASS: reset flushed traffic and %d randomized items relayed in order\n", N);
"#;

#[test]
fn head_body_tail_pipeline_is_lossless_with_and_without_body_cells() {
    for body_level in [0u32, 2u32, 8u32] {
        run_fifo_cosim("tapa_hs_pipeline", &[("BODY_LEVEL", body_level)], SCENARIO);
    }
}
