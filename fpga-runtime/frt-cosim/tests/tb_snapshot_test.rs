use frt_cosim::metadata::{ArgKind, ArgSpec, KernelSpec, Mode, StreamDir, StreamProtocol};
use frt_cosim::tb::verilator::VerilatorTbGenerator;
use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
use std::collections::HashMap;
use std::path::Path;

const DPI_LIB: &str = "/path/to/frt_dpi_xsim.so";
const PART: &str = "xc7a100tcsg324-1";

fn vadd(mode: Mode, args: Vec<ArgSpec>, registers: &[(&str, u32)]) -> KernelSpec {
    let mut spec = KernelSpec::new("vadd".into(), mode, args);
    match spec.mode {
        Mode::Hls => spec
            .verilog_files
            .push(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/vadd.v")),
        Mode::Vitis => spec.part_num = Some(PART.into()),
    }
    spec.scalar_register_map = registers
        .iter()
        .map(|&(name, offset)| (name.into(), offset))
        .collect();
    spec
}

fn buffer(name: &str, data_width: u32) -> ArgSpec {
    ArgSpec::new(
        0,
        name.into(),
        ArgKind::Mmap {
            data_width,
            addr_width: 64,
        },
    )
}

fn scalar(id: u32) -> ArgSpec {
    ArgSpec::new(id, "n".into(), ArgKind::Scalar { width: 32 })
}

fn stream(id: u32, name: &str, dir: StreamDir, protocol: StreamProtocol, depth: u32) -> ArgSpec {
    ArgSpec::new(
        id,
        name.into(),
        ArgKind::Stream {
            width: 32,
            depth,
            dir,
            protocol,
        },
    )
}

fn hls_spec() -> KernelSpec {
    let input = stream(2, "s", StreamDir::In, StreamProtocol::ApFifo, 16);
    vadd(
        Mode::Hls,
        vec![buffer("a", 512), scalar(1), input],
        &[("n", 0x18)],
    )
}

fn vitis_spec() -> KernelSpec {
    let input = stream(1, "s", StreamDir::In, StreamProtocol::Axis, 8);
    vadd(
        Mode::Vitis,
        vec![buffer("a", 32), input, scalar(2)],
        &[("a", 0x10), ("n", 0x1c)],
    )
}

fn banked_hls_spec() -> KernelSpec {
    let mut spec = vadd(
        Mode::Hls,
        vec![buffer("chan[0]", 512), scalar(1)],
        &[("n", 0x18)],
    );
    spec.top_name = "Bandwidth".into();
    spec.verilog_files.clear();
    spec
}

fn vitis_stream_out_spec() -> KernelSpec {
    let output = stream(1, "s_out", StreamDir::Out, StreamProtocol::Axis, 8);
    vadd(Mode::Vitis, vec![scalar(0), output], &[("n", 0x10)])
}

fn hls_stream_out_spec() -> KernelSpec {
    let output = stream(1, "s_out", StreamDir::Out, StreamProtocol::ApFifo, 16);
    vadd(Mode::Hls, vec![scalar(0), output], &[("n", 0x18)])
}

fn two_stream_out_spec(mode: Mode) -> KernelSpec {
    let protocol = match mode {
        Mode::Hls => StreamProtocol::ApFifo,
        Mode::Vitis => StreamProtocol::Axis,
    };
    let s = stream(1, "s_out", StreamDir::Out, protocol.clone(), 8);
    let t = stream(2, "t_out", StreamDir::Out, protocol, 8);
    let mut spec = vadd(mode, vec![scalar(0), s, t], &[("n", 0x10)]);
    spec.part_num = Some(PART.into());
    spec
}

fn bases(spec: &KernelSpec) -> HashMap<String, u64> {
    spec.args
        .iter()
        .filter(|arg| matches!(arg.kind, ArgKind::Mmap { .. }))
        .map(|arg| (arg.name.clone(), 0x1000_0000))
        .collect()
}

fn values(spec: &KernelSpec, n: u32) -> HashMap<u32, Vec<u8>> {
    let scalar = spec.args.iter().find(|arg| arg.name == "n").unwrap();
    HashMap::from([(scalar.id, n.to_le_bytes().to_vec())])
}

fn verilator(spec: &KernelSpec) -> String {
    VerilatorTbGenerator::new(spec, &bases(spec), &values(spec, 7))
        .render_tb()
        .unwrap()
}

fn xsim(spec: &KernelSpec, n: u32) -> String {
    XsimTbGenerator::new(
        spec,
        Path::new(DPI_LIB),
        &bases(spec),
        &values(spec, n),
        PART,
        XsimOptions::default(),
    )
    .render_tb()
    .unwrap()
}

fn tcl(spec: &KernelSpec, options: XsimOptions) -> String {
    XsimTbGenerator::new(
        spec,
        Path::new(DPI_LIB),
        &HashMap::new(),
        &HashMap::new(),
        PART,
        options,
    )
    .render_tcl(Path::new("/tmp/tb"))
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
    tb.require("tapa_stream_try_read");
    tb.require("tapa_stream_try_write");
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

    // One region per port: the host's segment for it, mapped in.
    tb.require("static MemRegion mem_a(0x0000000010000000ULL);");
    tb.require("mem_a.attach(\"a\");");
    // A hash map over the address space costs ~43 bytes of node per modeled
    // byte: a 16 MiB buffer took 738 MB of resident memory, versus 34 MB here.
    // (The header, not the word -- the region's comment names the type it
    // replaced.)
    assert!(!tb.contains("#include <unordered_map>"), "{tb}");
}

#[test]
fn verilator_hls_escapes_banked_mmap_names() {
    let tb = verilator(&banked_hls_spec());
    // Setup uses the conventional array spelling before Verilator emits its header.
    tb.require("axi_bus_chan_0().capture();");
    tb.require("dut->m_axi_chan_0_ARREADY");
    // Attaching the port's segment still uses the original name
    tb.require("mem_chan_0.attach(\"chan[0]\")");
}

#[test]
fn xsim_hls_tb_snapshot() {
    let spec = hls_spec();
    let tb = xsim(&spec, 3);
    tb.require("module tb_vadd");
    tb.require("tapa_axi_read");
    tb.require("repeat (2) @(posedge ap_clk);");
    assert!(!tb.contains("simulation timeout"));
    let tcl = tcl(&spec, XsimOptions::default());
    tcl.require("set_property top tb_vadd");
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
    let launch_idx = tcl.require("launch_simulation");
    assert!(write_run_idx < launch_idx, "{tcl}");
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
    assert!(!tcl.contains("-scripts_only"), "{tcl}");
    tcl.require("launch_simulation");
    // The GUI stays open for inspection once the run finishes.
    assert!(!tcl.contains("quit"), "{tcl}");
}

#[test]
fn xsim_hls_stream_output_is_serviced_on_posedge() {
    let tb = xsim(&hls_stream_out_spec(), 3);
    tb.require("return tapa_hls_stream_ostream_step(port, accepted, frame);");
    let (_, block) = tb.rsplit_once("always @(posedge ap_clk) begin").unwrap();
    block.require("stream_out_full_n_``ARG <= tb_vadd_frame#(N)::push(");
    block.require("PORT, stream_out_full_n_``ARG && stream_out_write_``ARG,");
    block.require(r#"`TAPA_COSIM_PUSH(s_out, 4, "s_out", 32, stream_out_eos_s_out)"#);
}

#[test]
fn xsim_preserves_utf8_queue_keys_separately_from_physical_pins() {
    let mut spec = hls_spec();
    spec.args[2].name = "naïve_s".into();
    spec.args[2].port = Some("s".into());
    let tb = xsim(&spec, 3);
    tb.require("string'(64'h6e61c3af76655f73)");
    tb.require(".s_dout(");
}

#[test]
fn xsim_hls_stream_input_refills_without_bubble() {
    let mut spec = hls_spec();
    spec.args.push(stream(
        3,
        "next_s",
        StreamDir::In,
        StreamProtocol::ApFifo,
        16,
    ));
    let tb = xsim(&spec, 3);
    // A temporary for s used to alias the held valid bit of next_s.
    assert_eq!(tb.matches("reg stream_in_have_``ARG ").count(), 1);
    let (_, block) = tb.rsplit_once("always @(posedge ap_clk) begin").unwrap();
    tb.require("held.have = tapa_stream_istream_step(port, held.have && ready, frame);");
    let slot = "{ stream_in_have_``ARG, stream_in_eos_``ARG, stream_in_data_``ARG }";
    block.require("next_slot = tb_vadd_frame#(N)::pull(");
    block.require(&format!("PORT, {slot},"));
    block.require("stream_read_``ARG, stream_in_bytes_``ARG);");
    block.require(&format!("{slot} <= next_slot;"));
    for name in ["s", "next_s"] {
        let state = format!("`TAPA_COSIM_INPUT({name}, 31, 4)");
        let call = format!(r#"`TAPA_COSIM_PULL({name}, 4, "{name}")"#);
        assert_eq!(tb.matches(&state).count(), 1);
        assert_eq!(block.matches(&call).count(), 1);
    }
    assert!(!tb.contains("always @(negedge ap_clk) begin"));
}

#[test]
fn verilator_hls_stream_input_refills_without_bubble() {
    let tb = verilator(&hls_spec());
    tb.require("have = tapa_stream_istream_step(port, consumed, frame.data());");
    let tick = tb.require("static void tick()");
    let settled = tick + tb[tick..].require("dut->eval();");
    let sample = tb.require("stream_in_s.consumed = stream_in_s.have && dut->s_read;");
    let edge = tick + tb[tick..].require("dut->ap_clk = 1;");
    assert!(settled < sample && sample < edge, "{tb}");
    let service = &tb[tb.require("static void service_streams()")..];
    service.require("stream_in_s.refill(\"s\");");
    service.require("stream_in_s.drive<32>(dut->s_dout, dut->s_empty_n);");
    assert!(!service.contains("&& dut->s_read"), "{tb}");
}

#[test]
fn xsim_hls_escapes_banked_mmap_names() {
    let mut spec = banked_hls_spec();
    let names = ["addr_mem", "mem_blk", "port"];
    for name in names {
        let mut arg = buffer(name, 512);
        arg.id = spec.args.len() as u32;
        spec.args.push(arg);
    }
    let tb = xsim(&spec, 7);
    // Each bus owns its queues and stays distinct from the address decoder.
    // The generated blocks for addr_mem and mem_blk used to alias.
    assert_eq!(tb.matches("axi_``ARG``_bus (").count(), 1);
    for name in names {
        let call = format!("`TAPA_COSIM_AXI({name}, (64, 1, 1), 511, 63, 0, 0, 0, 0)");
        assert_eq!(tb.matches(&call).count(), 1, "{tb}");
    }
    tb.require("m_axi_chan__05b0__05d_ARADDR");
    tb.require("\\m_axi_chan[0]_ARADDR");
    tb.require("\\chan[0]_offset");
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
    spec.scalar_register_map = HashMap::from([("a".into(), 0x10), ("result".into(), 0x1c)]);
    let bases = HashMap::from([("a".into(), 0x2000), ("result".into(), 0x1000)]);
    let values = HashMap::new();
    let cpp = VerilatorTbGenerator::new(&spec, &bases, &values)
        .render_tb()
        .unwrap();
    let render_sv = |spec: &KernelSpec| {
        XsimTbGenerator::new(
            spec,
            std::path::Path::new("dpi"),
            &bases,
            &values,
            "part",
            XsimOptions::default(),
        )
        .render_tb()
        .unwrap()
    };
    let sv = render_sv(&spec);
    assert_eq!(sv.matches("`TAPA_COSIM_CONNECT(m_axi_gmem, a)").count(), 1);
    sv.require(".BUS``_ARADDR(m_axi_``ARG``_ARADDR)");
    assert_eq!(cpp.matches("TAPA_COSIM_PINS(m_axi_gmem)").count(), 1);
    cpp.require("static MemRegion mem_a(0x0000000000002000ULL);");
    cpp.require("static MemRegion mem_result(0x0000000000001000ULL);");
    cpp.require("static MemRegion* const regions[] = {\n    &mem_result,\n    &mem_a,");
    cpp.require("return MemRegion::lookup(regions, addr);");
    let higher = sv.require("if (addr >= 64'h0000000000002000) return \"a\";");
    assert!(higher < sv.require("return \"result\";"));
    sv.require("ctrl_write(8'h10, 32'h00002000)");
    sv.require("ctrl_write(8'h1c, 32'h00001000)");

    // Direct addresses also belong to the arguments, even on one bus.
    spec.mode = Mode::Hls;
    let sv = render_sv(&spec);
    assert_eq!(sv.matches("`TAPA_COSIM_CONNECT(m_axi_gmem, a)").count(), 1);
    sv.require(".a_offset(64'h0000000000002000)");
    sv.require(".result_offset(64'h0000000000001000)");
}

#[test]
fn xsim_vitis_tb_contains_control_sequence() {
    let tb = xsim(&vitis_spec(), 7);
    tb.require("task automatic ctrl_write");
    tb.require("ctrl_write(8'h00, 32'h00000001);");
    tb.require("wait (interrupt === 1'b1);");
    tb.require("repeat (2) @(posedge ap_clk);");
    assert!(!tb.contains("simulation timeout"));
}

#[test]
fn xsim_vitis_stream_input_uses_direct_try_read_on_posedge() {
    let tb = xsim(&vitis_spec(), 7);
    let (_, block) = tb.rsplit_once("always @(posedge ap_clk) begin").unwrap();
    block.require("stream_ready_``ARG, ap_rst_n, stream_in_bytes_``ARG);");
    block.require(r#"`TAPA_COSIM_PULL(s, 4, "s")"#);
    let valid = tb.require("if (held.have || !reset_n) begin");
    let take = tb.require("if (ready) held.have = 0;");
    let get = tb.require("held.have = tapa_stream_try_read(port, frame);");
    assert!(valid < take && take < get);
    assert!(!tb.contains("always @(negedge ap_clk) begin"), "{tb}");
    assert!(!tb.contains("= tapa_stream_istream_step("), "{tb}");
}

#[test]
fn xsim_vitis_axis_output_uses_direct_write_handshake() {
    let tb = xsim(&vitis_stream_out_spec(), 7);
    // The beat must be consumed on the tready the DUT saw, not on a freshly
    // sampled queue state: the latter duplicates held beats and drops
    // released ones whenever the queue changes fullness mid-transfer.
    tb.require("stream_out_ready_``ARG <= tb_vadd_frame#(N)::push(");
    tb.require("PORT, stream_out_ready_``ARG && stream_out_valid_``ARG,");
    tb.require(r#"`TAPA_COSIM_PUSH(s_out, 4, "s_out", 32, stream_out_tlast_s_out)"#);
    tb.require("if (!accepted) return tapa_stream_can_write(port);");
    let consume = tb.require("if (!tapa_stream_try_write(port, frame))");
    let refresh = tb.rfind("return tapa_stream_can_write(port);").unwrap();
    assert!(consume < refresh, "{tb}");
}

#[test]
fn verilator_vitis_tb_uses_direct_axis_input_handshake() {
    let tb = verilator(&vitis_spec());
    tb.require("bool tapa_stream_try_read(const char* port, uint8_t* out);");
    tb.require("if (!have) have = tapa_stream_try_read(port, frame.data());");
    tb.require("stream_in_s.drive(\"s\", dut->s_TDATA,");
    tb.require("dut->s_TVALID, dut->s_TLAST, true);");
    let consume = tb.require("if (stream_in_s.have && dut->s_TVALID && dut->s_TREADY) {");
    let settle = tb.require("dut->eval();");
    let edge = tb.require("dut->ap_clk = 1;");
    assert!(settle < consume && consume < edge, "{tb}");
    assert!(!tb.contains("= tapa_stream_istream_step("), "{tb}");
}

#[test]
fn verilator_vitis_tb_uses_direct_axis_write_handshake() {
    let tb = verilator(&vitis_stream_out_spec());
    tb.require("bool tapa_stream_try_write(const char* port, const uint8_t* data);");
    tb.require("bool tapa_stream_can_write(const char* port);");
    tb.require("dut->s_out_TREADY = tapa_stream_can_write(\"s_out\");");
    tb.require("std::memcpy(frame.data(), &pin, Bytes);");
    tb.require("frame.back() = last;");
    tb.require("if (!tapa_stream_try_write(port, frame.data()))");
    let settle = tb.require("dut->eval();");
    let transfer = tb.require("if (dut->s_out_TVALID && dut->s_out_TREADY) {");
    let capture = tb.require("write_stream<4>(\"s_out\", dut->s_out_TDATA, dut->s_out_TLAST);");
    let edge = tb.require("dut->ap_clk = 1;");
    assert!(
        settle < transfer && transfer < capture && capture < edge,
        "{tb}"
    );
}

/// Each transfer owns its frame, even when two ports have the same width.
#[test]
fn verilator_keeps_output_streams_distinct() {
    for mode in [Mode::Hls, Mode::Vitis] {
        let tb = verilator(&two_stream_out_spec(mode));
        let buffer = "std::array<uint8_t, Bytes + 1> frame{};";
        assert_eq!(tb.matches(buffer).count(), 1);
        for name in ["s_out", "t_out"] {
            tb.require(&format!("write_stream<4>(\"{name}\", dut->{name}_"));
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
    tb.require("if (stream_out_valid_s_out) idle_cycles = 0;");
    let interrupt = tb.require("wait (interrupt === 1'b1);");
    let drain = tb.require("while (idle_cycles < 4)");
    let finish = tb.require("$finish;");
    assert!(interrupt < drain && drain < finish, "{tb}");
}

#[test]
fn xsim_tcl_includes_xci_tcl_and_legacy_elab_property() {
    let mut spec = vitis_spec();
    spec.verilog_files = vec![std::path::PathBuf::from("/tmp/rtl/top.v")];
    spec.xci_files = vec![std::path::PathBuf::from("/tmp/ip/example.xci")];
    spec.tcl_files = vec![std::path::PathBuf::from("/tmp/ip/setup_ip.tcl")];

    let tcl = tcl(
        &spec,
        XsimOptions {
            save_waveform: true,
            legacy: true,
            start_gui: false,
        },
    );
    tcl.require("add_files -norecurse -scan_for_includes [list /tmp/ip/example.xci]");
    tcl.require("source /tmp/ip/setup_ip.tcl");
    tcl.require("upgrade_ip -quiet [get_ips *]");
    tcl.require("set_property -name {xelab.more_options}");
    tcl.require("set_property -name {xsim.simulate.wdb}");
}
