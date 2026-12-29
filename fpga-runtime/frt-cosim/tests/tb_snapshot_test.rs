#[path = "common/args.rs"]
mod fixtures;

use fixtures::{mmap, scalar, stream32};
use frt_cosim::context::CosimContext;
use frt_cosim::metadata::{
    ArgKind, ArgSpec, KernelSpec, Mode, Register,
    StreamDir::{In, Out},
};
use frt_cosim::tb::xsim::XsimOptions;
use frt_cosim::tb::{verilator, xsim};
use std::path::Path;

const DPI_LIB: &str = "/path/to/frt_dpi_xsim.so";
const PART: &str = "xc7a100tcsg324-1";

fn vadd(mode: Mode, args: Vec<ArgSpec>, registers: &[(usize, u32)]) -> KernelSpec {
    let mut spec = KernelSpec::new("vadd".into(), mode, args);
    match spec.mode {
        Mode::Hls => spec
            .verilog_files
            .push(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/vadd.v")),
        Mode::Vitis => spec.part_num = Some(PART.into()),
    }
    for &(i, offset) in registers {
        spec.args[i].register = Register::Decoded(offset);
    }
    spec
}

fn hls_spec() -> KernelSpec {
    let input = stream32(2, "s", In, 16);
    vadd(
        Mode::Hls,
        vec![mmap(0, "a", 512), scalar(1, "n", 32), input],
        &[],
    )
}

fn vitis_spec() -> KernelSpec {
    let input = stream32(1, "s", In, 8);
    vadd(
        Mode::Vitis,
        vec![mmap(0, "a", 32), input, scalar(2, "n", 32)],
        &[(0, 0x10), (2, 0x1c)],
    )
}

fn banked_hls_spec() -> KernelSpec {
    KernelSpec::new(
        "Bandwidth".into(),
        Mode::Hls,
        vec![mmap(0, "chan[0]", 512), scalar(1, "n", 32)],
    )
}

fn vitis_stream_out_spec() -> KernelSpec {
    let output = stream32(1, "s_out", Out, 8);
    vadd(Mode::Vitis, vec![scalar(0, "n", 32), output], &[(0, 0x10)])
}

fn hls_stream_out_spec() -> KernelSpec {
    let output = stream32(1, "s_out", Out, 16);
    vadd(Mode::Hls, vec![scalar(0, "n", 32), output], &[])
}

fn two_stream_out_spec(mode: Mode) -> KernelSpec {
    let s = stream32(1, "s_out", Out, 8);
    let t = stream32(2, "t_out", Out, 8);
    let mut spec = vadd(mode, vec![scalar(0, "n", 32), s, t], &[(0, 0x10)]);
    spec.part_num = Some(PART.into());
    spec
}

fn context(spec: &KernelSpec, n: u32) -> CosimContext {
    let mut ctx = CosimContext::new(spec).unwrap();
    let scalar = spec.args.iter().find(|arg| arg.name == "n").unwrap();
    ctx.scalars.insert(scalar.id, n.to_le_bytes().to_vec());
    ctx
}

fn verilator(spec: &KernelSpec) -> String {
    verilator::render_tb(spec, &context(spec, 7)).unwrap()
}

fn xsim(spec: &KernelSpec, n: u32) -> String {
    xsim::render_tb(spec, &context(spec, n)).unwrap()
}

fn tcl(spec: &KernelSpec, options: XsimOptions) -> String {
    xsim::render_tcl(
        spec,
        Path::new("/tmp/tb"),
        Path::new(DPI_LIB),
        PART,
        options,
    )
    .unwrap()
}

trait TestbenchText {
    /// Check the exact spelling and return its first position for ordering checks.
    #[track_caller]
    fn require(&self, marker: &str) -> usize;
}

impl TestbenchText for str {
    fn require(&self, marker: &str) -> usize {
        let Some(offset) = self.find(marker) else {
            panic!("missing {marker:?} in\n{self}");
        };
        offset
    }
}

#[test]
fn verilator_hls_tb_snapshot() {
    let tb = verilator(&hls_spec());
    tb.require("service_all_axi");
    tb.require("tapa_stream_pull");
    tb.require("tapa_stream_push");
    tb.require("tapa_stream_can_write");
    tb.require("dut->BUS##_ARADDR");
    tb.require("TAPA_COSIM_PINS(m_axi_a)");
    tb.require("for (uint64_t cycle = 0;; ++cycle)");
    assert!(!tb.contains("kTimeoutCycles"));
    assert!(!tb.contains("simulation timeout"));
}

#[test]
fn verilator_models_device_memory_as_a_flat_array_per_port() {
    let tb = verilator(&hls_spec());

    tb.require(r#"tapa_axi_bind("a", 0, 0x0000000010000000ULL);"#);
    // A hash map over the address space costs ~43 bytes of node per modeled
    // byte: a 16 MiB buffer took 738 MB of resident memory, versus 34 MB here.
    assert!(!tb.contains("#include <unordered_map>"), "{tb}");
}

#[test]
fn verilator_hls_escapes_banked_mmap_names() {
    let tb = verilator(&banked_hls_spec());
    // Setup uses the conventional array spelling before Verilator emits its header.
    tb.require("service(axi_bus_0());");
    require_verilator_sample(&tb, "service_all_axi([](auto& bus) { bus.capture(); });");
    tb.require("dut->m_axi_chan_0_ARREADY");
    // Attaching the port's segment still uses the original name
    tb.require(r#"tapa_axi_bind("chan[0]", 0,"#);
}

#[test]
fn xsim_hls_tb_snapshot() {
    let spec = hls_spec();
    let tb = xsim(&spec, 3);
    tb.require("module tb_vadd");
    tb.require("tapa_axi_beat(bus, addr, bytes, N, data, M'(WSTRB), wr)");
    tb.require("transfer(bus, name, rd.addr, rd.bytes, 0)");
    tb.require("transfer(bus, name, wr.addr, wr.bytes, 1)");
    tb.require("repeat (2) @(posedge ap_clk);");
    tb.require("tapa_completed = 1;\n  $finish;");
    assert!(!tb.contains("simulation timeout"));
    let tcl = tcl(&spec, XsimOptions::default());
    tcl.require("set_property top tb_vadd");
    tcl.require("set_property -name xsim.elaborate.xelab.more_options");
    tcl.require("set_property XELAB.MT_LEVEL off [get_filesets sim_1]");
    tcl.require("set custom_tcl \"/tmp/tb/xsim_init.tcl\"");
    // The generated simulate.sh does not quote the script's path: a batch
    // run names it relative to the simulation directory and copies it there.
    tcl.require("set_property -name {xsim.simulate.custom_tcl} -value xsim_init.tcl");
    tcl.require("file copy -force $custom_tcl xsim_init.tcl");
    tcl.require("set_property -name {xsim.simulate.runtime} -value {0ns}");
    // Headless runs drive the generated scripts: Vivado's in-process bridge
    // crashes while spawning the engine on 2025.2.
    tcl.require("launch_simulation -scripts_only");
    tcl.require("exec ./$step.sh");
    let write_run_idx = tcl.require("puts $custom_tcl_fd \"run all\"");
    let check = tcl.require(r#"if {[get_value /tb_vadd/tapa_completed] ne "1"} {exit 1}"#);
    assert!(
        write_run_idx < check && check < tcl.require("launch_simulation"),
        "{tcl}"
    );
}

#[test]
fn xsim_tcl_hands_the_gui_run_to_launch_simulation() {
    let tcl = tcl(
        &vitis_spec(),
        XsimOptions {
            start_gui: true,
            ..XsimOptions::default()
        },
    );
    assert!(!tcl.contains("-scan_for_includes"), "{tcl}");
    assert!(!tcl.contains("-scripts_only"), "{tcl}");
    tcl.require("launch_simulation");
    // The GUI stays open for inspection once the run finishes.
    assert!(!tcl.contains("quit"), "{tcl}");
}

#[test]
fn xsim_hls_stream_output_is_serviced_on_posedge() {
    let tb = xsim(&hls_stream_out_spec(), 3);
    tb.require(r#"`TAPA_COSIM_OUTPUT(1, 31, 4, "s_out")"#);
    tb.require("stream_id_``ARG = bind_stream(PORT, N+1, 0);");
    let push = tb.require("status = tapa_stream_push(port, scratch, 1);");
    tb.require("if (status < 0) $fatal");
    let ready = tb.require("return status != 0;");
    assert!(!tb[push..ready].contains("tapa_stream_can_write"), "{tb}");
    let (_, block) = tb.rsplit_once("always @(posedge ap_clk) begin").unwrap();
    block.require("stream_out_full_n_``ARG <= push(");
    block.require(
        "stream_id_``ARG, ap_rst_n && stream_out_full_n_``ARG && stream_out_write_``ARG);",
    );
    block
        .require("scratch[BITS+7:0] = {7'b0, stream_out_eos_``ARG, BITS'(stream_out_data_``ARG)};");
    block.require("`TAPA_COSIM_PUSH(1, 32)");
}

#[test]
fn queue_ids_are_distinct_from_utf8_keys_and_physical_pins() {
    let mut spec = hls_spec();
    spec.args[2].id = 119;
    spec.args[2].name = "naïve_s".into();
    spec.args[2].port = Some("s".into());
    let tb = xsim(&spec, 3);
    tb.require("`TAPA_COSIM_INPUT(119, 4, string'(64'h6e61c3af76655f73))");
    tb.require(".s_dout({stream_in_eos_119, stream_in_data_119[31:0]})");
    verilator(&spec).require("stream_in_119.drive<32>(dut->s_dout,");

    spec.args.push(stream32(119, "next_s", In, 16));
    let ctx = context(&spec, 3);
    for (id, issue) in [(119, "share id 119"), (118, "out of ID order")] {
        spec.args[3].id = id;
        for render in [verilator::render_tb, xsim::render_tb] {
            let error = render(&spec, &ctx).unwrap_err().to_string();
            error.require(issue);
            error.require("naïve_s");
            error.require("next_s");
        }
    }
}

#[test]
fn xsim_hls_stream_input_refills_without_bubble() {
    let mut spec = hls_spec();
    spec.args.push(ArgSpec::new(
        3,
        "next_s".into(),
        ArgKind::Stream {
            width: 72,
            depth: 16,
            dir: In,
        },
    ));
    let tb = xsim(&spec, 3);
    // One DPI signature holds the widest frame. Each marker follows
    // its own padded payload, including on the narrower channel.
    tb.require("typedef bit [79:0] frame_t;");
    // A temporary for s used to alias the held valid bit of next_s.
    assert_eq!(tb.matches("reg stream_in_have_``ARG ").count(), 1);
    let (_, block) = tb.rsplit_once("always @(posedge ap_clk) begin").unwrap();
    tb.require("stream_id_``ARG = bind_stream(PORT, N+1, 1);");
    tb.require("have = tapa_stream_pull(port, 1, retire, scratch);");
    let request =
        block.require("if (!stream_in_have_``ARG || (ap_rst_n && stream_read_``ARG)) begin");
    let refill = block.require("pull(stream_id_``ARG, stream_in_have_``ARG);");
    let valid = block.require("stream_in_have_``ARG <= have;");
    let data =
        block.require("if (have) {stream_in_eos_``ARG, stream_in_data_``ARG} <= scratch[8*N:0];");
    assert!(request < refill && refill < valid && valid < data);
    for (id, name, bytes) in [(2, "s", 4), (3, "next_s", 9)] {
        let state = format!(r#"`TAPA_COSIM_INPUT({id}, {bytes}, "{name}")"#);
        let call = format!("`TAPA_COSIM_PULL({id}, {bytes})");
        assert_eq!(tb.matches(&state).count(), 1);
        assert_eq!(block.matches(&call).count(), 1);
    }
    assert!(!tb.contains("always @(negedge ap_clk) begin"));
}

/// Check the first sample, so an earlier unsettled read fails too.
fn require_verilator_sample(tb: &str, marker: &str) -> usize {
    let tick = tb.require("static void tick()");
    let settled = tick + tb[tick..].require("dut->eval();");
    let sample = tb.require(marker);
    let edge = tick + tb[tick..].require("dut->ap_clk = 1;");
    assert!(settled < sample && sample < edge, "{tb}");
    sample
}

#[test]
fn verilator_hls_stream_input_refills_without_bubble() {
    let tb = verilator(&hls_spec());
    tb.require(
        "if (!have || consumed) have = tapa_stream_pull(port, true, consumed, frame.data());",
    );
    tb.require("consumed = have && read;");
    require_verilator_sample(&tb, "stream_in_2.capture(dut->s_read);");
    let service = &tb[tb.require("static void service_streams()")..];
    tb.require(r#"stream_in_2.port = checked_stream(tapa_stream_bind("s", 5, 1));"#);
    service.require("stream_in_2.refill();");
    service.require("stream_in_2.drive<32>(dut->s_dout, dut->s_empty_n);");
    assert!(!service.contains("dut->s_read"), "{tb}");
}

#[test]
fn xsim_hls_escapes_banked_mmap_names() {
    let mut spec = banked_hls_spec();
    let names = ["addr_mem", "mem_blk", "port"];
    for name in names {
        spec.args.push(mmap(spec.args.len() as u32, name, 512));
    }
    let tb = xsim(&spec, 7);
    // Each bus owns its queues and stays distinct from the address decoder.
    // The generated blocks for addr_mem and mem_blk used to alias.
    assert_eq!(tb.matches("axi_``ARG``_bus (").count(), 1);
    for id in [2, 3, 4] {
        let call =
            format!("`TAPA_COSIM_AXI({id}, 64, $bits(m_axi_{id}_ARID), $bits(m_axi_{id}_AWID))");
        assert_eq!(tb.matches(&call).count(), 1, "{tb}");
    }
    tb.require("m_axi_0_ARADDR");
    tb.require("\\m_axi_chan[0]_ARADDR");
    tb.require("\\chan[0]_offset");
}

/// A compact master can drop waveform outputs while retaining, for
/// example, its own lock width. Keep every simulated channel connected.
#[test]
fn simulated_axi_pins_follow_the_catalog_and_optional_outputs_can_vary() {
    use std::fmt::Write;
    use tapa_protocol::{m_axi_compact_ports, PortDir};

    let mut spec = KernelSpec::new("Top".into(), Mode::Hls, vec![mmap(0, "a", 64)]);
    let rtl = tempfile::NamedTempFile::new().unwrap();
    let mut code =
        String::from("module Top(); input [63:0] a_offset; output [1:0] m_axi_a_ARLOCK;");
    for pin in m_axi_compact_ports() {
        let dir = if pin.direction == PortDir::Input {
            "input"
        } else {
            "output"
        };
        let id = if matches!(pin.suffix, "_ARID" | "_RID") {
            7
        } else {
            3
        };
        writeln!(
            code,
            "{dir} [{}:0] m_axi_a{};",
            pin.width(64, 64, id) - 1,
            pin.suffix
        )
        .unwrap();
    }
    code.push_str("endmodule");
    std::fs::write(rtl.path(), &code).unwrap();
    spec.verilog_files.push(rtl.path().to_owned());
    let tb = xsim::render_tb(&spec, &CosimContext::default()).unwrap();
    tb.require("`TAPA_COSIM_ACTIVE(m_axi_a, 0)");
    tb.require("`TAPA_COSIM_AXI(0, 8, 7, 3)");
    for suffix in ["_AWLEN", "_ARBURST", "_AWBURST"] {
        tb.require(&format!(
            "`TAPA_COSIM_PIN(m_axi_a{suffix}, m_axi_0{suffix})"
        ));
    }
    tb.require("`TAPA_COSIM_PIN(m_axi_a_ARLOCK, m_axi_0_ARLOCK)");
    tb.require("$bits(dut.PORT )");
    assert!(!tb.contains("`TAPA_COSIM_PIN(m_axi_a_AWLOCK,"));

    // WVALID = 2'b10 writes only in Verilator. A short AWSIZE leaves
    // undriven bits in XSim and can acknowledge a zero-byte write.
    for (pin, msb) in [("WVALID", 0), ("AWSIZE", 2), ("ARLEN", 7), ("BRESP", 1)] {
        let pin = format!("m_axi_a_{pin}");
        let broken = code.replace(&format!("[{msb}:0] {pin}"), &format!("[3:0] {pin}"));
        std::fs::write(rtl.path(), broken).unwrap();
        for render in [verilator::render_tb, xsim::render_tb] {
            let err = render(&spec, &CosimContext::default()).unwrap_err();
            assert!(err.to_string().contains(&pin), "{err}");
        }
    }
}

#[test]
fn one_shared_axi_bus_routes_distinct_buffers_without_reordering_registers() {
    let mut spec = frt_cosim::metadata::xo::parse_kernel_xml(
        r#"<kernel name="Top">
            <arg id="0" name="a" addressQualifier="1" port="m_axi_gmem"/>
            <arg id="1" name="result" addressQualifier="1" port="m_axi_gmem"/>
        </kernel>"#,
    )
    .unwrap();
    spec.args[0].register = Register::Decoded(0x10);
    spec.args[1].register = Register::Decoded(0x1c);
    let mut ctx = CosimContext::new(&spec).unwrap();
    ctx.buffers.get_mut("a").unwrap().base_addr = 0x2000;
    ctx.buffers.get_mut("result").unwrap().base_addr = 0x1000;
    let cpp = verilator::render_tb(&spec, &ctx).unwrap();
    let render_sv = |spec: &KernelSpec| xsim::render_tb(spec, &ctx).unwrap();
    let sv = render_sv(&spec);
    assert_eq!(sv.matches("`TAPA_COSIM_PINS(m_axi_gmem, 0)").count(), 1);
    sv.require("`TAPA_COSIM_PIN(BUS``_ARADDR, m_axi_``ARG``_ARADDR)");
    assert_eq!(cpp.matches("TAPA_COSIM_PINS(m_axi_gmem)").count(), 1);
    cpp.require(r#"bind_axi<4>("a", 0,"#);
    let lower = cpp.require(r#"tapa_axi_bind("result", 0, 0x0000000000001000ULL);"#);
    assert!(lower < cpp.require(r#"tapa_axi_bind("a", 0, 0x0000000000002000ULL);"#));
    let lower = sv.require(r#"tapa_axi_bind("result", 0, 64'h0000000000001000);"#);
    assert!(lower < sv.require(r#"tapa_axi_bind("a", 0, 64'h0000000000002000);"#));
    sv.require("ctrl_write(8'h10, 32'h00002000)");
    sv.require("ctrl_write(8'h1c, 32'h00001000)");

    // Direct addresses also belong to the arguments, even on one bus.
    spec.mode = Mode::Hls;
    let sv = render_sv(&spec);
    assert_eq!(sv.matches("`TAPA_COSIM_PINS(m_axi_gmem, 0)").count(), 1);
    sv.require(".a_offset(64'h0000000000002000)");
    sv.require(".result_offset(64'h0000000000001000)");
}

#[test]
fn xsim_vitis_tb_contains_control_sequence() {
    let tb = xsim(&vitis_spec(), 7);
    tb.require("task automatic ctrl_write");
    tb.require("ctrl_write(8'h00, 32'h00000001);");
    tb.require("wait (ap_rst_n && interrupt === 1'b1);");
    tb.require("repeat (2) @(posedge ap_clk);");
    assert!(!tb.contains("simulation timeout"));
}

#[test]
fn xsim_vitis_stream_input_uses_direct_try_read_on_posedge() {
    let tb = xsim(&vitis_spec(), 7);
    let (_, block) = tb.rsplit_once("always @(posedge ap_clk) begin").unwrap();
    tb.require(r#"`TAPA_COSIM_INPUT(1, 4, "s")"#);
    block.require("`TAPA_COSIM_PULL(1, 4)");
    let valid = block.require("if (stream_in_have_``ARG || !ap_rst_n) begin");
    let take = block.require("if (stream_ready_``ARG) stream_in_have_``ARG <= 0;");
    tb.require("have = tapa_stream_pull(port, 0, retire, scratch);");
    let get = block.require("pull(stream_id_``ARG, 0);");
    assert!(valid < take && take < get);
    assert!(!tb.contains("always @(negedge ap_clk) begin"), "{tb}");
}

#[test]
fn xsim_vitis_axis_output_uses_direct_write_handshake() {
    let tb = xsim(&vitis_stream_out_spec(), 7);
    // The beat must be consumed on the tready the DUT saw, not on a freshly
    // sampled queue state: the latter duplicates held beats and drops
    // released ones whenever the queue changes fullness mid-transfer.
    tb.require("stream_out_ready_``ARG <= push(");
    tb.require("stream_id_``ARG, ap_rst_n && stream_out_ready_``ARG && stream_out_valid_``ARG);");
    tb.require("scratch[BITS+7:0] = {7'b0, stream_out_tlast_``ARG, BITS'(stream_out_data_``ARG)};");
    tb.require(r#"`TAPA_COSIM_OUTPUT(1, 31, 4, "s_out")"#);
    tb.require("`TAPA_COSIM_PUSH(1, 32)");
    tb.require("if (!accepted) return tapa_stream_can_write(port);");
    let consume = tb.require("status = tapa_stream_push(port, scratch, 0);");
    tb[consume..].require("if (status == 0) return tapa_stream_can_write(port);");
}

#[test]
fn verilator_vitis_tb_uses_direct_axis_input_handshake() {
    let tb = verilator(&vitis_spec());
    tb.require(
        "uint8_t tapa_stream_pull(uint32_t port, uint8_t fifo, uint8_t retire, uint8_t* out);",
    );
    tb.require(
        "if (!have || consumed) have = tapa_stream_pull(port, false, consumed, frame.data());",
    );
    tb.require("refill();");
    tb.require(r#"stream_in_1.port = checked_stream(tapa_stream_bind("s", 5, 1));"#);
    tb.require("stream_in_1.drive(dut->s_TDATA,");
    tb.require("dut->s_TVALID, dut->s_TLAST);");
    tb.require("consumed = have && read;");
    require_verilator_sample(&tb, "stream_in_1.capture(dut->s_TVALID && dut->s_TREADY);");
}

#[test]
fn verilator_vitis_tb_uses_direct_axis_write_handshake() {
    let tb = verilator(&vitis_stream_out_spec());
    tb.require("int tapa_stream_push(uint32_t port, const uint8_t* data, uint8_t stall_if_full);");
    tb.require("uint8_t tapa_stream_can_write(uint32_t port);");
    tb.require("out.port = checked_stream(tapa_stream_bind(out.name, out.bytes, 0));");
    tb.require("dut->s_out_TREADY = tapa_stream_can_write(outputs[0].port);");
    tb.require("std::memcpy(frame.data(), &pin, Bytes);");
    tb.require("frame.back() = last;");
    tb.require("checked_stream(tapa_stream_push(port, frame.data(), false));");
    let transfer = require_verilator_sample(&tb, "if (dut->s_out_TVALID && dut->s_out_TREADY) {");
    let capture = require_verilator_sample(
        &tb,
        "write_stream<4>(outputs[0].port, dut->s_out_TDATA, dut->s_out_TLAST);",
    );
    assert!(transfer < capture, "{tb}");
}

/// Each transfer owns its frame, even when two ports have the same width.
#[test]
fn verilator_keeps_output_streams_distinct() {
    for mode in [Mode::Hls, Mode::Vitis] {
        let tb = verilator(&two_stream_out_spec(mode));
        let buffer = "std::array<uint8_t, Bytes + 1> frame{};";
        assert_eq!(tb.matches(buffer).count(), 1);
        tb.require("{ \"s_out\", 5 },\n  { \"t_out\", 5 },");
        for (index, name) in ["s_out", "t_out"].into_iter().enumerate() {
            tb.require(&format!(
                "write_stream<4>(outputs[{index}].port, dut->{name}_"
            ));
        }
    }
}

/// Kernel completion leaves beats in the output AXIS adapter FIFOs; stopping
/// the clock right there strands them and the host waits for data that never
/// arrives.
#[test]
fn verilator_vitis_tb_drains_output_streams_after_completion() {
    let tb = verilator(&vitis_stream_out_spec());
    tb.require("if (dut->s_out_TVALID) idle_cycles = 0;");
    let interrupt = tb.require("__SYM__interrupt");
    let drain = tb.require("drain_output_streams();");
    assert!(interrupt < drain, "{tb}");
}

/// See `verilator_vitis_tb_drains_output_streams_after_completion`: the same
/// truncation loses beats under xsim, where it showed up as a hung host.
#[test]
fn xsim_vitis_tb_drains_output_streams_before_finish() {
    let tb = xsim(&vitis_stream_out_spec(), 7);
    tb.require("if (stream_out_valid_1) idle_cycles = 0;");
    let interrupt = tb.require("wait (ap_rst_n && interrupt === 1'b1);");
    let drain = tb.require("while (idle_cycles < 4)");
    let finish = tb.require("$finish;");
    assert!(interrupt < drain && drain < finish, "{tb}");
}

#[test]
fn xsim_tcl_includes_xci_tcl_and_legacy_elab_property() {
    let mut spec = vitis_spec();
    spec.verilog_files = vec!["top.sv".into(), "child module.v".into()];
    spec.tcl_files = vec!["setup_ip.tcl".into()];
    spec.xci_files = vec!["left.xci".into(), "right.xci".into()];

    let tcl = tcl(
        &spec,
        XsimOptions {
            save_waveform: true,
            legacy: true,
            start_gui: false,
        },
    );
    let rtl = tcl.require(r"add_files -norecurse -scan_for_includes [list top.sv child\ module.v]");
    let script = tcl.require("source setup_ip.tcl");
    let ip = tcl.require("add_files -norecurse -scan_for_includes [list left.xci right.xci]");
    let upgrade = tcl.require("upgrade_ip -quiet [get_ips *]");
    assert!(rtl < script && script < ip && ip < upgrade, "{tcl}");
    tcl.require("set_property -name xelab.more_options");
    tcl.require("set_property -name {xsim.simulate.wdb}");
}
