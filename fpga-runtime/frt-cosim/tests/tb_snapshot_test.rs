#[path = "common/args.rs"]
mod fixtures;

use fixtures::{mmap, scalar, stream32};
use frt_cosim::context::CosimContext;
use frt_cosim::metadata::{
    ArgKind, ArgSpec, KernelSpec, Mode, Register,
    StreamDir::{In, Out},
};
use frt_cosim::runner::xsim::XsimRunner;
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

fn verilator(spec: &KernelSpec) -> verilator::Testbench {
    verilator::render_tb(spec, &context(spec, 7)).unwrap()
}

fn xsim(spec: &KernelSpec, n: u32) -> String {
    xsim::render_tb(spec, &context(spec, n)).unwrap()
}

fn xsim_files(spec: &KernelSpec, options: XsimOptions) -> (String, String) {
    let runner = XsimRunner {
        dpi_lib: DPI_LIB.into(),
        part_num_override: Some(PART.into()),
        options,
    };
    runner
        .render(spec, &context(spec, 3), Path::new("/tmp/tb"))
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
    let verilator::Testbench {
        wrapper, driver, ..
    } = verilator(&hls_spec());
    wrapper.require("always @(posedge drive_memory)");
    wrapper.require("always @(posedge ap_clk) if (ap_rst_n)");
    wrapper.require(r#"axi_0_bus.drive(0, "a");"#);
    wrapper.require(r#"axi_0_bus.capture(0, "a");"#);
    // The DPI call binds one flat segment, not one entry per byte.
    wrapper.require(r#"tapa_axi_bind("a", 0, 64'h0000000010000000);"#);
    driver.require("for (uint64_t cycle = 0;; ++cycle)");
    assert!(!driver.contains("kTimeoutCycles"));
    assert!(!driver.contains("simulation timeout"));
}

#[test]
fn xsim_hls_tb_snapshot() {
    let mut spec = hls_spec();
    // An IP after the DUT can reserve the usual wrapper name.
    let child = tempfile::NamedTempFile::with_suffix(".sv").unwrap();
    std::fs::write(child.path(), "module tb_vaddx(); endmodule").unwrap();
    spec.verilog_files.push(child.path().into());
    let (tb, tcl) = xsim_files(&spec, XsimOptions::default());
    tb.require("module tb_vaddxx");
    tb.require("tapa_axi_beat(bus, addr, bytes, N, data, M'(WSTRB), wr)");
    tb.require("transfer(bus, name, rd.addr, rd.bytes, 0)");
    tb.require("transfer(bus, name, wr.addr, wr.bytes, 1)");
    tb.require("repeat (2) @(posedge ap_clk);");
    tb.require("tapa_completed = 1;\n  $finish;");
    assert!(!tb.contains("simulation timeout"));
    tcl.require("set_property top tb_vaddxx ");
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
    let check = tcl.require(r#"if {[get_value /tb_vaddxx/tapa_completed] ne "1"} {exit 1}"#);
    assert!(
        write_run_idx < check && check < tcl.require("launch_simulation"),
        "{tcl}"
    );
}

#[test]
fn xsim_tcl_hands_the_gui_run_to_launch_simulation() {
    let (_, tcl) = xsim_files(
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
fn xsim_outputs_commit_on_the_sampled_handshake() {
    let hls = xsim(&hls_stream_out_spec(), 3);
    let axis = xsim(&vitis_stream_out_spec(), 7);
    // Sampling queue space before accepting the beat can duplicate a held
    // write or drop a released one when queue fullness changes mid-cycle.
    for tb in [&hls, &axis] {
        tb.require(r#"`TAPA_COSIM_STREAM(1, 32, 4, "s_out")"#);
        tb.require("stream_id_``ARG = bind_stream(PORT, N+1, 0);");
        tb.require("if (status < 0) $fatal");
        let (_, block) = tb.rsplit_once("always @(posedge ap_clk) begin").unwrap();
        block.require("stream_ready_``ARG <= push(");
        block.require("stream_id_``ARG, ap_rst_n && stream_ready_``ARG && stream_valid_``ARG);");
        block.require("scratch[8*N+7:0] = {7'b0, stream_token_``ARG[BITS], (8*N)'(stream_token_``ARG[BITS-1:0])};");
        block.require("`TAPA_COSIM_PUSH(1, 32, 4)");
    }
    let push = hls.require("status = tapa_stream_push(port, scratch, 1);");
    let ready = hls.require("return status != 0;");
    assert!(!hls[push..ready].contains("tapa_stream_can_write"), "{hls}");
    hls.require("while (idle_cycles < 1)");
    axis.require("if (!accepted) return tapa_stream_can_write(port);");
    let consume = axis.require("status = tapa_stream_push(port, scratch, 0);");
    axis[consume..].require("if (status == 0) return tapa_stream_can_write(port);");
}

#[test]
fn queue_ids_are_distinct_from_utf8_keys_and_physical_pins() {
    let mut spec = hls_spec();
    spec.args[2].id = 119;
    spec.args[2].name = "naïve_s".into();
    spec.args[2].port = Some("s".into());
    for tb in [xsim(&spec, 3), verilator(&spec).wrapper] {
        tb.require("`TAPA_COSIM_STREAM(119, 32, 4, string'(64'h6e61c3af76655f73))");
        tb.require(".s_dout(stream_token_119)");
    }

    spec.args.drain(..2);
    spec.args.push(stream32(119, "next_s", In, 16));
    spec.args[1].port = Some("next_s".into());
    let ctx = CosimContext::default();
    for (id, name, issue) in [
        (119, "next_s", "share id 119"),
        (118, "next_s", "out of ID order"),
        (120, "naïve_s", "host stream 'naïve_s'"),
    ] {
        spec.args[1].id = id;
        spec.args[1].name = name.into();
        for mode in [Mode::Hls, Mode::Vitis] {
            spec.mode = mode;
            for error in [
                verilator::render_tb(&spec, &ctx).unwrap_err(),
                xsim::render_tb(&spec, &ctx).unwrap_err(),
            ] {
                let error = error.to_string();
                error.require(issue);
                error.require("naïve_s");
                error.require(name);
            }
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
    assert_eq!(tb.matches("reg stream_valid_``ARG ").count(), 1);
    let (_, block) = tb.rsplit_once("always @(posedge ap_clk) begin").unwrap();
    tb.require("stream_id_``ARG = bind_stream(PORT, N+1, 1);");
    tb.require("have = tapa_stream_pull(port, 1, retire, scratch);");
    let request =
        block.require("if (!stream_valid_``ARG || (ap_rst_n && stream_ready_``ARG)) begin");
    let refill = block.require("pull(stream_id_``ARG, stream_valid_``ARG);");
    let valid = block.require("stream_valid_``ARG <= have;");
    let data = block.require("if (have) stream_token_``ARG <= {scratch[8*N], scratch[BITS-1:0]};");
    assert!(request < refill && refill < valid && valid < data);
    for (id, name, bytes) in [(2, "s", 4), (3, "next_s", 9)] {
        let state = format!(r#"`TAPA_COSIM_STREAM({id}, 32, {bytes}, "{name}")"#);
        let call = format!("`TAPA_COSIM_PULL({id}, 32, {bytes})");
        assert_eq!(tb.matches(&state).count(), 1);
        assert_eq!(block.matches(&call).count(), 1);
    }
    assert!(!tb.contains("always @(negedge ap_clk) begin"));
}

#[test]
fn verilator_hls_stream_input_refills_without_bubble() {
    let verilator::Testbench {
        wrapper, driver, ..
    } = verilator(&hls_spec());
    let edge = wrapper.require("always @(posedge ap_clk) if (ap_rst_n)");
    assert!(edge < wrapper.require("consumed_2 <= stream_valid_2 && stream_ready_2;"));
    wrapper.require("if (!stream_valid_``ARG || consumed_``ARG) begin");
    wrapper.require("pull(stream_id_``ARG, consumed_``ARG);");
    wrapper.require("have = tapa_stream_pull(port, 1, retire, scratch);");
    let rising = driver.require("dut->ap_clk = 1;");
    let sample = &driver[rising..];
    assert!(sample.require("dut->eval();") < sample.require("dut->drive_streams = service;"));
}

#[test]
fn both_wrappers_escape_banked_mmap_names() {
    let mut spec = banked_hls_spec();
    let names = ["addr_mem", "mem_blk", "port"];
    for name in names {
        spec.args.push(mmap(spec.args.len() as u32, name, 512));
    }
    for tb in [xsim(&spec, 7), verilator(&spec).wrapper] {
        tb.require(r#"tapa_axi_bind("chan[0]", 0,"#);
        // Each bus owns its queues and stays distinct from the address decoder.
        // The generated blocks for addr_mem and mem_blk used to alias.
        assert_eq!(tb.matches("axi_``ARG``_bus (").count(), 1);
        for id in [2, 3, 4] {
            let call = format!(
                "`TAPA_COSIM_AXI({id}, 64, $bits(m_axi_{id}_ARID), $bits(m_axi_{id}_AWID))"
            );
            assert_eq!(tb.matches(&call).count(), 1, "{tb}");
        }
        tb.require("m_axi_0_ARADDR");
        tb.require("\\m_axi_chan[0]_ARADDR");
        tb.require("\\chan[0]_offset");
    }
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
        let ctx = CosimContext::default();
        for err in [
            verilator::render_tb(&spec, &ctx).unwrap_err(),
            xsim::render_tb(&spec, &ctx).unwrap_err(),
        ] {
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
    let render_sv = |spec: &KernelSpec| xsim::render_tb(spec, &ctx).unwrap();
    let sv = render_sv(&spec);
    let native = verilator::render_tb(&spec, &ctx).unwrap();
    for tb in [&sv, &native.wrapper] {
        assert_eq!(tb.matches("`TAPA_COSIM_PINS(m_axi_gmem, 0)").count(), 1);
        tb.require("`TAPA_COSIM_PIN(BUS``_ARADDR, m_axi_``ARG``_ARADDR)");
        let lower = tb.require(r#"tapa_axi_bind("result", 0, 64'h0000000000001000);"#);
        assert!(lower < tb.require(r#"tapa_axi_bind("a", 0, 64'h0000000000002000);"#));
        tb.require("{ 32'h10, 32'h00002000 }");
        tb.require("{ 32'h1c, 32'h00001000 }");
    }

    // Direct addresses also belong to the arguments, even on one bus.
    spec.mode = Mode::Hls;
    let sv = render_sv(&spec);
    assert_eq!(sv.matches("`TAPA_COSIM_PINS(m_axi_gmem, 0)").count(), 1);
    sv.require(".a_offset(64'h0000000000002000)");
    sv.require(".result_offset(64'h0000000000001000)");
}

#[test]
fn vitis_tb_programs_complete_control_words() {
    let spec = vitis_spec();
    let tb = xsim(&spec, 7);
    let native = verilator(&spec);
    for sv in [&tb, &native.wrapper] {
        sv.require("task automatic ctrl_write");
        sv.require("ctrl_write(startup[word_index]);");
        sv.require("{ 32'h00, 32'h00000001 }");
        sv.require("if ($bits(dut.s_axi_control_AWREADY) != 1)");
        sv.require("if ($bits(dut.s_axi_control_WDATA) < 32)");
        sv.require("if ($bits(dut.s_axi_control_WSTRB) < 4)");
    }
    tb.require("wait (ap_rst_n && interrupt === 1'b1);");
    tb.require("repeat (2) @(posedge ap_clk);");
    assert!(!tb.contains("simulation timeout"));
}

#[test]
fn xsim_vitis_stream_input_uses_direct_try_read_on_posedge() {
    let tb = xsim(&vitis_spec(), 7);
    let (_, block) = tb.rsplit_once("always @(posedge ap_clk) begin").unwrap();
    tb.require(r#"`TAPA_COSIM_STREAM(1, 32, 4, "s")"#);
    block.require("`TAPA_COSIM_PULL(1, 32, 4)");
    let valid = block.require("if (stream_valid_``ARG || !ap_rst_n) begin");
    let take = block.require("if (stream_ready_``ARG) stream_valid_``ARG <= 0;");
    tb.require("have = tapa_stream_pull(port, 0, retire, scratch);");
    let get = block.require("pull(stream_id_``ARG, 0);");
    assert!(valid < take && take < get);
    assert!(!tb.contains("always @(negedge ap_clk) begin"), "{tb}");
}

#[test]
fn verilator_vitis_tb_uses_direct_axis_input_handshake() {
    let verilator::Testbench {
        wrapper, driver, ..
    } = verilator(&vitis_spec());
    driver.require("dut->drive_streams = service && running;");
    wrapper.require("have = tapa_stream_pull(port, 0, retire, scratch);");
    wrapper.require(r#"`TAPA_COSIM_STREAM(1, 32, 4, "s")"#);
    wrapper.require(".s_TDATA(stream_token_1[31:0])");
    wrapper.require(".s_TLAST(stream_token_1[32])");
    wrapper.require("consumed_1 <= stream_valid_1 && stream_ready_1;");
}

#[test]
fn verilator_vitis_tb_uses_direct_axis_write_handshake() {
    let tb = verilator(&vitis_stream_out_spec()).wrapper;
    let room = tb.require("stream_ready_1 <= tapa_stream_can_write(stream_id_1);");
    let edge = tb.require("always @(posedge ap_clk) if (ap_rst_n)");
    let write = tb
        .require("if (stream_ready_``ARG && stream_valid_``ARG) void'(push(stream_id_``ARG, 1));");
    assert!(room < edge && edge < write);
    tb.require("status = tapa_stream_push(port, scratch, 0);");
    tb.require("scratch[8*N+7:0] = {7'b0, stream_token_``ARG[BITS], (8*N)'(stream_token_``ARG[BITS-1:0])};");
}

#[test]
fn equal_width_outputs_keep_distinct_slots() {
    for mode in [Mode::Hls, Mode::Vitis] {
        let spec = two_stream_out_spec(mode);
        for tb in [xsim(&spec, 7), verilator(&spec).wrapper] {
            for (id, name) in [(1, "s_out"), (2, "t_out")] {
                tb.require(&format!(r#"`TAPA_COSIM_STREAM({id}, 32, 4, "{name}")"#));
                tb.require(&format!("`TAPA_COSIM_PUSH({id}, 32, 4)"));
            }
        }
    }
}

/// Kernel completion leaves beats in the output AXIS adapter FIFOs; stopping
/// the clock right there strands them and the host waits for data that never
/// arrives.
#[test]
fn vitis_tb_drains_output_streams_after_completion() {
    let spec = vitis_stream_out_spec();
    let native = verilator(&spec);
    let tb = xsim(&spec, 7);
    for wrapper in [&tb, &native.wrapper] {
        wrapper.require("if (stream_valid_1) idle_cycles = 0;");
        wrapper.require("if (drain_cycle_count > 10000000)");
    }
    native
        .wrapper
        .require("always @(posedge check_outputs) check_drain();");
    let done = native.driver.require("__SYM__interrupt");
    assert!(done < native.driver.require("dut->check_outputs = 1;"));
    native.driver.require("while (!dut->drained);");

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

    let (_, tcl) = xsim_files(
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
