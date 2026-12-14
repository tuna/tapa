use frt_cosim::metadata::{ArgKind, ArgSpec, KernelSpec, Mode, StreamDir};
use frt_cosim::tb::verilator::VerilatorTbGenerator;
use std::collections::HashMap;

fn hls_verilog_files() -> Vec<std::path::PathBuf> {
    vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/vadd.v")]
}

fn hls_spec() -> KernelSpec {
    KernelSpec {
        top_name: "vadd".into(),
        mode: Mode::Hls,
        part_num: None,
        verilog_files: hls_verilog_files(),
        tcl_files: vec![],
        xci_files: vec![],
        scalar_register_map: HashMap::from([("n".into(), 0x18u32)]),
        host_tasks: Vec::new(),
        rings: Vec::new(),
        args: vec![
            ArgSpec::new(
                0,
                "a".into(),
                ArgKind::Mmap {
                    data_width: 512,
                    addr_width: 64,
                },
            ),
            ArgSpec::new(1, "n".into(), ArgKind::Scalar { width: 32 }),
            ArgSpec::new(
                2,
                "s".into(),
                ArgKind::Stream {
                    width: 32,
                    depth: 16,
                    dir: StreamDir::In,
                    protocol: frt_cosim::metadata::StreamProtocol::ApFifo,
                },
            ),
        ],
    }
}

fn vitis_spec() -> KernelSpec {
    KernelSpec {
        top_name: "vadd".into(),
        mode: Mode::Vitis,
        part_num: Some("xc7a100tcsg324-1".into()),
        verilog_files: vec![],
        tcl_files: vec![],
        xci_files: vec![],
        scalar_register_map: HashMap::from([("a".into(), 0x10u32), ("n".into(), 0x1cu32)]),
        host_tasks: Vec::new(),
        rings: Vec::new(),
        args: vec![
            ArgSpec::new(
                0,
                "a".into(),
                ArgKind::Mmap {
                    data_width: 32,
                    addr_width: 64,
                },
            ),
            ArgSpec::new(
                1,
                "s".into(),
                ArgKind::Stream {
                    width: 32,
                    depth: 8,
                    dir: StreamDir::In,
                    protocol: frt_cosim::metadata::StreamProtocol::Axis,
                },
            ),
            ArgSpec::new(2, "n".into(), ArgKind::Scalar { width: 32 }),
        ],
    }
}

fn vitis_stream_out_spec() -> KernelSpec {
    KernelSpec {
        top_name: "vadd".into(),
        mode: Mode::Vitis,
        part_num: Some("xc7a100tcsg324-1".into()),
        verilog_files: vec![],
        tcl_files: vec![],
        xci_files: vec![],
        scalar_register_map: HashMap::from([("n".into(), 0x10u32)]),
        host_tasks: Vec::new(),
        rings: Vec::new(),
        args: vec![
            ArgSpec::new(0, "n".into(), ArgKind::Scalar { width: 32 }),
            ArgSpec::new(
                1,
                "s_out".into(),
                ArgKind::Stream {
                    width: 32,
                    depth: 8,
                    dir: StreamDir::Out,
                    protocol: frt_cosim::metadata::StreamProtocol::Axis,
                },
            ),
        ],
    }
}

fn two_stream_out_spec(mode: Mode) -> KernelSpec {
    let protocol = match mode {
        Mode::Hls => frt_cosim::metadata::StreamProtocol::ApFifo,
        Mode::Vitis => frt_cosim::metadata::StreamProtocol::Axis,
    };
    let verilog_files = if mode == Mode::Hls {
        hls_verilog_files()
    } else {
        vec![]
    };
    KernelSpec {
        top_name: "vadd".into(),
        mode,
        part_num: Some("xc7a100tcsg324-1".into()),
        verilog_files,
        tcl_files: vec![],
        xci_files: vec![],
        scalar_register_map: HashMap::from([("n".into(), 0x10u32)]),
        host_tasks: Vec::new(),
        rings: Vec::new(),
        args: vec![
            ArgSpec::new(0, "n".into(), ArgKind::Scalar { width: 32 }),
            ArgSpec::new(
                1,
                "s_out".into(),
                ArgKind::Stream {
                    width: 32,
                    depth: 8,
                    dir: StreamDir::Out,
                    protocol: protocol.clone(),
                },
            ),
            ArgSpec::new(
                2,
                "t_out".into(),
                ArgKind::Stream {
                    width: 32,
                    depth: 8,
                    dir: StreamDir::Out,
                    protocol,
                },
            ),
        ],
    }
}

fn banked_hls_spec() -> KernelSpec {
    KernelSpec {
        top_name: "Bandwidth".into(),
        mode: Mode::Hls,
        part_num: None,
        verilog_files: vec![],
        tcl_files: vec![],
        xci_files: vec![],
        scalar_register_map: HashMap::from([("n".into(), 0x18u32)]),
        host_tasks: Vec::new(),
        rings: Vec::new(),
        args: vec![
            ArgSpec::new(
                0,
                "chan[0]".into(),
                ArgKind::Mmap {
                    data_width: 512,
                    addr_width: 64,
                },
            ),
            ArgSpec::new(1, "n".into(), ArgKind::Scalar { width: 32 }),
        ],
    }
}

fn hls_stream_out_spec() -> KernelSpec {
    KernelSpec {
        top_name: "vadd".into(),
        mode: Mode::Hls,
        part_num: None,
        verilog_files: hls_verilog_files(),
        tcl_files: vec![],
        xci_files: vec![],
        scalar_register_map: HashMap::from([("n".into(), 0x18u32)]),
        host_tasks: Vec::new(),
        rings: Vec::new(),
        args: vec![
            ArgSpec::new(0, "n".into(), ArgKind::Scalar { width: 32 }),
            ArgSpec::new(
                1,
                "s_out".into(),
                ArgKind::Stream {
                    width: 32,
                    depth: 16,
                    dir: StreamDir::Out,
                    protocol: frt_cosim::metadata::StreamProtocol::ApFifo,
                },
            ),
        ],
    }
}

#[test]
fn verilator_hls_tb_snapshot() {
    let spec = hls_spec();
    let base_addrs = std::collections::HashMap::from([("a".into(), 0x1000_0000u64)]);
    let scalar_vals = std::collections::HashMap::from([(1u32, vec![7u8, 0, 0, 0])]);
    let generator = VerilatorTbGenerator::new(&spec, &base_addrs, &scalar_vals);
    let tb = generator.render_tb().expect("render");
    assert!(tb.contains("service_all_axi"));
    assert!(tb.contains("tapa_stream_try_read"));
    assert!(tb.contains("tapa_stream_try_write"));
    assert!(tb.contains("tapa_stream_can_write"));
    assert!(tb.contains("m_axi_a_ARADDR"));
    assert!(tb.contains("for (uint64_t cycle = 0;; ++cycle)"));
    assert!(!tb.contains("kTimeoutCycles"));
    assert!(!tb.contains("simulation timeout"));
}

#[test]
fn verilator_models_device_memory_as_a_flat_array_per_port() {
    let spec = hls_spec();
    let base_addrs = std::collections::HashMap::from([("a".into(), 0x1000_0000u64)]);
    let scalar_vals = std::collections::HashMap::from([(1u32, vec![7u8, 0, 0, 0])]);
    let generator = VerilatorTbGenerator::new(&spec, &base_addrs, &scalar_vals);
    let tb = generator.render_tb().expect("render");

    // One region per port: the host's segment for it, mapped in.
    assert!(
        tb.contains("static MemRegion mem_a(0x0000000010000000ULL);"),
        "{tb}"
    );
    assert!(tb.contains("mem_a.attach(\"a\");"), "{tb}");
    // A hash map over the address space costs ~43 bytes of node per modeled
    // byte: a 16 MiB buffer took 738 MB of resident memory, versus 34 MB here.
    // (The header, not the word -- the region's comment names the type it
    // replaced.)
    assert!(!tb.contains("#include <unordered_map>"), "{tb}");
}

#[test]
fn verilator_hls_escapes_banked_mmap_names() {
    let spec = banked_hls_spec();
    let base_addrs = std::collections::HashMap::from([("chan[0]".into(), 0x1000_0000u64)]);
    let scalar_vals = std::collections::HashMap::from([(1u32, vec![7u8, 0, 0, 0])]);
    let generator = VerilatorTbGenerator::new(&spec, &base_addrs, &scalar_vals);
    let tb = generator.render_tb().expect("render");
    // Setup uses the conventional array spelling before Verilator emits its header.
    assert!(tb.contains("rd_q_chan_0"), "{tb}");
    assert!(tb.contains("dut->m_axi_chan_0_ARREADY"), "{tb}");
    // Attaching the port's segment still uses the original name
    assert!(tb.contains("mem_chan_0.attach(\"chan[0]\")"), "{tb}");
}

#[test]
fn xsim_hls_tb_snapshot() {
    use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
    let spec = hls_spec();
    let base_addrs = std::collections::HashMap::from([("a".into(), 0x1000_0000u64)]);
    let scalar_vals = std::collections::HashMap::from([(1u32, vec![3u8, 0, 0, 0])]);
    let generator = XsimTbGenerator::new(
        &spec,
        std::path::Path::new("/path/to/frt_dpi_xsim.so"),
        &base_addrs,
        &scalar_vals,
        "xc7a100tcsg324-1",
        XsimOptions::default(),
    );
    let tb = generator.render_tb().expect("render tb");
    assert!(tb.contains("module tb_vadd"));
    assert!(tb.contains("tapa_axi_read"));
    assert!(tb.contains("repeat (2) @(posedge ap_clk);"));
    assert!(!tb.contains("simulation timeout"));
    let tcl = generator
        .render_tcl(std::path::Path::new("/tmp/tb"))
        .expect("render tcl");
    assert!(tcl.contains("set_property top tb_vadd"));
    assert!(tcl.contains("set_property XELAB.MT_LEVEL off [get_filesets sim_1]"));
    assert!(
        tcl.contains("set custom_tcl \"/tmp/tb/xsim_init.tcl\""),
        "{tcl}"
    );
    // The generated simulate.sh does not quote the script's path: a batch
    // run names it relative to the simulation directory and copies it there.
    assert!(
        tcl.contains("set_property -name {xsim.simulate.custom_tcl} -value xsim_init.tcl"),
        "{tcl}"
    );
    assert!(
        tcl.contains("file copy -force $custom_tcl xsim_init.tcl"),
        "{tcl}"
    );
    assert!(
        tcl.contains("set_property -name {xsim.simulate.runtime} -value {0ns}"),
        "{tcl}"
    );
    // Headless runs drive the generated scripts: Vivado's in-process bridge
    // crashes while spawning the engine on 2025.2.
    assert!(tcl.contains("launch_simulation -scripts_only"), "{tcl}");
    assert!(tcl.contains("exec ./$step.sh"), "{tcl}");
    let write_run_idx = tcl
        .find("puts $custom_tcl_fd \"run all\"")
        .expect("run all");
    let launch_idx = tcl.find("launch_simulation").expect("launch");
    assert!(write_run_idx < launch_idx, "{tcl}");
}

#[test]
fn xsim_tcl_hands_the_gui_run_to_launch_simulation() {
    use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
    let spec = vitis_spec();
    let base_addrs = std::collections::HashMap::from([("a".into(), 0x1000_0000u64)]);
    let scalar_vals = std::collections::HashMap::from([(2u32, vec![7u8, 0, 0, 0])]);
    let generator = XsimTbGenerator::new(
        &spec,
        std::path::Path::new("/path/to/frt_dpi_xsim.so"),
        &base_addrs,
        &scalar_vals,
        "xc7a100tcsg324-1",
        XsimOptions {
            start_gui: true,
            ..XsimOptions::default()
        },
    );
    let tcl = generator
        .render_tcl(std::path::Path::new("/tmp/tb"))
        .expect("render tcl");
    assert!(!tcl.contains("-scripts_only"), "{tcl}");
    assert!(tcl.contains("launch_simulation"), "{tcl}");
    // The GUI stays open for inspection once the run finishes.
    assert!(!tcl.contains("quit"), "{tcl}");
}

#[test]
fn xsim_hls_stream_output_is_serviced_on_posedge() {
    use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
    let spec = hls_stream_out_spec();
    let base_addrs = HashMap::new();
    let scalar_vals = std::collections::HashMap::from([(0u32, vec![3u8, 0, 0, 0])]);
    let generator = XsimTbGenerator::new(
        &spec,
        std::path::Path::new("/path/to/frt_dpi_xsim.so"),
        &base_addrs,
        &scalar_vals,
        "xc7a100tcsg324-1",
        XsimOptions::default(),
    );
    let tb = generator.render_tb().expect("render tb");
    assert!(tb.contains("always @(posedge ap_clk) begin"));
    assert!(tb.contains("stream_out_full_n_s_out <= tapa_hls_stream_ostream_step("));
    assert!(tb.contains("stream_out_full_n_s_out && stream_out_write_s_out,"));
}

#[test]
fn xsim_hls_stream_input_refills_without_bubble() {
    use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
    let spec = hls_spec();
    let base_addrs = std::collections::HashMap::from([("a".into(), 0x1000_0000u64)]);
    let scalar_vals = std::collections::HashMap::from([(1u32, vec![3u8, 0, 0, 0])]);
    let generator = XsimTbGenerator::new(
        &spec,
        std::path::Path::new("/path/to/frt_dpi_xsim.so"),
        &base_addrs,
        &scalar_vals,
        "xc7a100tcsg324-1",
        XsimOptions::default(),
    );
    let tb = generator.render_tb().expect("render tb");
    let step_idx = tb
        .find("stream_in_have_next_s = tapa_stream_istream_step(")
        .expect("istream step");
    let posedge_idx = tb[..step_idx]
        .rfind("always @(posedge ap_clk) begin")
        .expect("posedge stream block");
    assert!(
        tb.contains("stream_in_have_next_s = tapa_stream_istream_step("),
        "{tb}"
    );
    assert!(tb.contains("stream_in_have_s && stream_read_s,"), "{tb}");
    assert!(
        tb.contains("stream_in_have_s <= stream_in_have_next_s;"),
        "{tb}"
    );
    assert!(!tb[..step_idx].contains("always @(negedge ap_clk) begin"));
    assert!(posedge_idx < step_idx);
}

#[test]
fn verilator_hls_stream_input_refills_without_bubble() {
    let spec = hls_spec();
    let base_addrs = std::collections::HashMap::from([("a".into(), 0x1000_0000u64)]);
    let scalar_vals = std::collections::HashMap::from([(1u32, vec![7u8, 0, 0, 0])]);
    let generator = VerilatorTbGenerator::new(&spec, &base_addrs, &scalar_vals);
    let tb = generator.render_tb().expect("render");
    assert!(
        tb.contains("stream_in_have_s = tapa_stream_istream_step("),
        "{tb}"
    );
    let tick = tb.find("static void tick()").expect("clock driver");
    let settled = tick + tb[tick..].find("dut->eval();").expect("settle inputs");
    let sample = tb
        .find("stream_in_consumed_s = stream_in_have_s && dut->s_read;")
        .expect("sample input handshake");
    let edge = tick + tb[tick..].find("dut->ap_clk = 1;").expect("rising edge");
    assert!(settled < sample && sample < edge, "{tb}");
    let service = &tb[tb.find("static void service_streams()").expect("streams")..];
    assert!(service.contains("stream_in_consumed_s,"), "{tb}");
    assert!(!service.contains("&& dut->s_read"), "{tb}");
}

#[test]
fn xsim_hls_escapes_banked_mmap_names() {
    use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
    let spec = banked_hls_spec();
    let base_addrs = std::collections::HashMap::from([("chan[0]".into(), 0x1000_0000u64)]);
    let scalar_vals = std::collections::HashMap::from([(1u32, vec![7u8, 0, 0, 0])]);
    let generator = XsimTbGenerator::new(
        &spec,
        std::path::Path::new("/path/to/frt_dpi_xsim.so"),
        &base_addrs,
        &scalar_vals,
        "xc7a100tcsg324-1",
        XsimOptions::default(),
    );
    let tb = generator.render_tb().expect("render tb");
    assert!(tb.contains("m_axi_chan__05b0__05d_ARADDR"));
    assert!(tb.contains("\\m_axi_chan[0]_ARADDR"));
    assert!(tb.contains("\\chan[0]_offset"));
}

#[test]
fn one_shared_axi_bus_routes_distinct_buffers_without_reordering_registers() {
    use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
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
    assert_eq!(sv.matches(".m_axi_gmem_ARADDR(").count(), 1);
    assert_eq!(cpp.matches("dut->m_axi_gmem_ARADDR").count(), 1);
    assert!(cpp.contains("addr >= 0x0000000000002000ULL ? mem_a : mem_result"));
    assert!(sv.contains(r#"addr >= 64'h0000000000002000 ? string'("a") : string'("result")"#));
    assert!(sv.contains("ctrl_write(8'h10, 32'h00002000)"));
    assert!(sv.contains("ctrl_write(8'h1c, 32'h00001000)"));

    // Direct addresses also belong to the arguments, even on one bus.
    spec.mode = Mode::Hls;
    let sv = render_sv(&spec);
    assert_eq!(sv.matches(".m_axi_gmem_ARADDR(").count(), 1);
    assert!(sv.contains(".a_offset(64'h0000000000002000)"));
    assert!(sv.contains(".result_offset(64'h0000000000001000)"));
}

#[test]
fn xsim_vitis_tb_contains_control_sequence() {
    use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
    let spec = vitis_spec();
    let base_addrs = std::collections::HashMap::from([("a".into(), 0x1000_0000u64)]);
    let scalar_vals = std::collections::HashMap::from([(2u32, vec![7u8, 0, 0, 0])]);
    let generator = XsimTbGenerator::new(
        &spec,
        std::path::Path::new("/path/to/frt_dpi_xsim.so"),
        &base_addrs,
        &scalar_vals,
        "xc7a100tcsg324-1",
        XsimOptions::default(),
    );
    let tb = generator.render_tb().expect("render tb");
    assert!(tb.contains("task automatic ctrl_write"));
    assert!(tb.contains("ctrl_write(8'h00, 32'h00000001);"));
    assert!(tb.contains("wait (interrupt === 1'b1);"));
    assert!(tb.contains("repeat (2) @(posedge ap_clk);"));
    assert!(!tb.contains("simulation timeout"));
}

#[test]
fn xsim_vitis_stream_input_uses_direct_try_read_on_posedge() {
    use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
    let spec = vitis_spec();
    let base_addrs = std::collections::HashMap::from([("a".into(), 0x1000_0000u64)]);
    let scalar_vals = std::collections::HashMap::from([(2u32, vec![7u8, 0, 0, 0])]);
    let generator = XsimTbGenerator::new(
        &spec,
        std::path::Path::new("/path/to/frt_dpi_xsim.so"),
        &base_addrs,
        &scalar_vals,
        "xc7a100tcsg324-1",
        XsimOptions::default(),
    );
    let tb = generator.render_tb().expect("render tb");
    assert!(tb.contains("always @(posedge ap_clk) begin"), "{tb}");
    assert!(
        tb.contains("got_stream_s = tapa_stream_try_read(\"s\", stream_in_bytes_s);"),
        "{tb}"
    );
    assert!(
        tb.contains("if (stream_in_have_s && stream_ready_s) begin"),
        "{tb}"
    );
    assert!(!tb.contains("always @(negedge ap_clk) begin"), "{tb}");
    assert!(
        !tb.contains("stream_in_have_s = tapa_stream_istream_step("),
        "{tb}"
    );
}

#[test]
fn xsim_vitis_axis_output_uses_direct_write_handshake() {
    use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
    let spec = vitis_stream_out_spec();
    let base_addrs = std::collections::HashMap::new();
    let scalar_vals = std::collections::HashMap::from([(0u32, vec![7u8, 0, 0, 0])]);
    let generator = XsimTbGenerator::new(
        &spec,
        std::path::Path::new("/path/to/frt_dpi_xsim.so"),
        &base_addrs,
        &scalar_vals,
        "xc7a100tcsg324-1",
        XsimOptions::default(),
    );
    let tb = generator.render_tb().expect("render tb");
    // The beat must be consumed on the tready the DUT saw, not on a freshly
    // sampled queue state: the latter duplicates held beats and drops
    // released ones whenever the queue changes fullness mid-transfer.
    assert!(
        tb.contains("if (stream_out_valid_s_out && stream_out_ready_s_out) begin"),
        "{tb}"
    );
    assert!(
        tb.contains("stream_out_ready_s_out <= tapa_stream_can_write(\"s_out\");"),
        "{tb}"
    );
    assert!(
        tb.contains("if (!tapa_stream_try_write(\"s_out\", stream_out_bytes_s_out))"),
        "{tb}"
    );
    // tready must be refreshed after the push so the next cycle sees the
    // room the push consumed.
    let consume = tb.find("tapa_stream_try_write(\"s_out\"").expect("push");
    let refresh = tb
        .find("stream_out_ready_s_out <= tapa_stream_can_write")
        .expect("tready refresh");
    assert!(consume < refresh, "{tb}");
}

#[test]
fn verilator_vitis_tb_uses_direct_axis_input_handshake() {
    let spec = vitis_spec();
    let base_addrs = std::collections::HashMap::from([("a".into(), 0x1000_0000u64)]);
    let scalar_vals = std::collections::HashMap::from([(2u32, vec![7u8, 0, 0, 0])]);
    let generator = VerilatorTbGenerator::new(&spec, &base_addrs, &scalar_vals);
    let tb = generator.render_tb().expect("render");
    assert!(
        tb.contains("bool tapa_stream_try_read(const char* port, uint8_t* out);"),
        "{tb}"
    );
    assert!(
        tb.contains("stream_in_have_s = tapa_stream_try_read(\"s\", stream_in_data_s.data());"),
        "{tb}"
    );
    assert!(
        tb.contains("if (stream_in_have_s && dut->s_TVALID && dut->s_TREADY) {"),
        "{tb}"
    );
    let settle = tb.find("dut->eval();").expect("settle driven inputs");
    let consume = tb
        .find("if (stream_in_have_s && dut->s_TVALID && dut->s_TREADY) {")
        .expect("input handshake");
    let edge = tb.find("dut->ap_clk = 1;").expect("rising edge");
    assert!(settle < consume && consume < edge, "{tb}");
    assert!(
        !tb.contains("stream_in_have_s = tapa_stream_istream_step("),
        "{tb}"
    );
}

#[test]
fn verilator_vitis_tb_uses_direct_axis_write_handshake() {
    let spec = vitis_stream_out_spec();
    let base_addrs = std::collections::HashMap::new();
    let scalar_vals = std::collections::HashMap::from([(0u32, vec![7u8, 0, 0, 0])]);
    let generator = VerilatorTbGenerator::new(&spec, &base_addrs, &scalar_vals);
    let tb = generator.render_tb().expect("render");
    assert!(
        tb.contains("bool tapa_stream_try_write(const char* port, const uint8_t* data);"),
        "{tb}"
    );
    assert!(
        tb.contains("bool tapa_stream_can_write(const char* port);"),
        "{tb}"
    );
    assert!(
        tb.contains("bool can_write_s_out = tapa_stream_can_write(\"s_out\");"),
        "{tb}"
    );
    assert!(
        tb.contains("dut->s_out_TREADY = can_write_s_out ? 1 : 0;"),
        "{tb}"
    );
    assert!(
        tb.contains("if (!tapa_stream_try_write(\"s_out\", stream_out_bytes_s_out.data()))"),
        "{tb}"
    );
    let settle = tb.find("dut->eval();").expect("settle driven inputs");
    let transfer = tb
        .find("if (dut->s_out_TVALID && dut->s_out_TREADY) {")
        .expect("output handshake");
    let capture = tb
        .find("std::memcpy(stream_out_bytes_s_out.data()")
        .expect("capture output payload");
    let edge = tb.find("dut->ap_clk = 1;").expect("rising edge");
    assert!(
        settle < transfer && transfer < capture && capture < edge,
        "{tb}"
    );
}

/// Every per-argument local in `tick` must carry the argument's
/// identifier: a shared name compiles for one output stream but is a
/// redefinition for two.
#[test]
fn verilator_names_each_output_stream_buffer_after_its_argument() {
    for mode in [Mode::Hls, Mode::Vitis] {
        let spec = two_stream_out_spec(mode);
        let base_addrs = std::collections::HashMap::new();
        let scalar_vals = std::collections::HashMap::from([(0u32, vec![7u8, 0, 0, 0])]);
        let generator = VerilatorTbGenerator::new(&spec, &base_addrs, &scalar_vals);
        let tb = generator.render_tb().expect("render");
        assert!(tb.contains("stream_out_bytes_s_out{};"), "{tb}");
        assert!(tb.contains("stream_out_bytes_t_out{};"), "{tb}");
        assert!(!tb.contains("> data{};"), "{tb}");
    }
}

/// Kernel completion leaves beats in the output AXIS adapter FIFOs; stopping
/// the clock right there strands them and the host waits for data that never
/// arrives.
#[test]
fn verilator_vitis_tb_drains_output_streams_after_completion() {
    let spec = vitis_stream_out_spec();
    let base_addrs = std::collections::HashMap::new();
    let scalar_vals = std::collections::HashMap::from([(0u32, vec![7u8, 0, 0, 0])]);
    let generator = VerilatorTbGenerator::new(&spec, &base_addrs, &scalar_vals);
    let tb = generator.render_tb().expect("render");
    assert!(
        tb.contains("if (dut->s_out_TVALID) idle_cycles = 0;"),
        "{tb}"
    );
    let interrupt = tb.find("__SYM__interrupt").expect("completion check");
    let drain = tb.find("drain_output_streams();").expect("drain call");
    assert!(interrupt < drain, "{tb}");
}

/// See `verilator_vitis_tb_drains_output_streams_after_completion`: the same
/// truncation loses beats under xsim, where it showed up as a hung host.
#[test]
fn xsim_vitis_tb_drains_output_streams_before_finish() {
    use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
    let spec = vitis_stream_out_spec();
    let base_addrs = std::collections::HashMap::new();
    let scalar_vals = std::collections::HashMap::from([(0u32, vec![7u8, 0, 0, 0])]);
    let generator = XsimTbGenerator::new(
        &spec,
        std::path::Path::new("/path/to/frt_dpi_xsim.so"),
        &base_addrs,
        &scalar_vals,
        "xc7a100tcsg324-1",
        XsimOptions::default(),
    );
    let tb = generator.render_tb().expect("render tb");
    assert!(
        tb.contains("if (stream_out_valid_s_out) idle_cycles = 0;"),
        "{tb}"
    );
    let interrupt = tb
        .find("wait (interrupt === 1'b1);")
        .expect("completion wait");
    let drain = tb.find("while (idle_cycles < 4)").expect("drain loop");
    let finish = tb.find("$finish;").expect("finish");
    assert!(interrupt < drain && drain < finish, "{tb}");
}

#[test]
fn xsim_tcl_includes_xci_tcl_and_legacy_elab_property() {
    use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
    let mut spec = vitis_spec();
    spec.verilog_files = vec![std::path::PathBuf::from("/tmp/rtl/top.v")];
    spec.xci_files = vec![std::path::PathBuf::from("/tmp/ip/example.xci")];
    spec.tcl_files = vec![std::path::PathBuf::from("/tmp/ip/setup_ip.tcl")];

    let base_addrs = std::collections::HashMap::from([("a".into(), 0x1000_0000u64)]);
    let scalar_vals = std::collections::HashMap::from([(2u32, vec![7u8, 0, 0, 0])]);
    let generator = XsimTbGenerator::new(
        &spec,
        std::path::Path::new("/path/to/frt_dpi_xsim.so"),
        &base_addrs,
        &scalar_vals,
        "xc7a100tcsg324-1",
        XsimOptions {
            save_waveform: true,
            legacy: true,
            start_gui: false,
        },
    );
    let tcl = generator
        .render_tcl(std::path::Path::new("/tmp/tb"))
        .expect("render tcl");
    assert!(tcl.contains("add_files -norecurse -scan_for_includes [list /tmp/ip/example.xci]"));
    assert!(tcl.contains("source /tmp/ip/setup_ip.tcl"));
    assert!(tcl.contains("upgrade_ip -quiet [get_ips *]"));
    assert!(tcl.contains("set_property -name {xelab.more_options}"));
    assert!(tcl.contains("set_property -name {xsim.simulate.wdb}"));
}
