use frt_cosim::context::CosimContext;
use frt_cosim::metadata::zip_pkg::spec_from_task_graph;
use frt_cosim::metadata::{self, ArgKind, KernelSpec, Mode, StreamDir};
use frt_cosim::tb::{verilator, xsim};
use tapa_ir::port::{ArgCategory, Port};
use tapa_ir::{HostTask, SynthTarget, Target, Task, TaskGraph, TaskLevel};

#[path = "common/archive.rs"]
mod archive;
#[path = "../../../tapa-core/tapa-ir/tests/common/tasks.rs"]
mod tasks;
use archive::write_archive;

fn verilator_wrapper(spec: &KernelSpec, ctx: &CosimContext) -> frt_cosim::error::Result<String> {
    verilator::render_tb(spec, ctx).map(|tb| tb.wrapper)
}

const KERNEL_XML: &str = r#"<?xml version="1.0"?>
<root>
  <kernel name="vadd">
    <args>
      <arg name="a" addressQualifier="1" id="0" port="m_axi_a" dataWidth="512" addrWidth="64"/>
      <arg name="n" addressQualifier="0" id="1" width="32"/>
      <arg name="s" addressQualifier="4" id="2" port="s_axis_s" dataWidth="32" depth="16"/>
    </args>
  </kernel>
</root>"#;

#[test]
fn parse_vitis_kernel_xml() {
    let spec = metadata::xo::parse_kernel_xml(KERNEL_XML).expect("parse");
    assert_eq!(spec.top_name, "vadd");
    assert_eq!(spec.mode, Mode::Vitis);
    assert_eq!(spec.args.len(), 3);
    assert!(matches!(spec.args[0].kind, ArgKind::Mmap { .. }));
    assert!(matches!(spec.args[1].kind, ArgKind::Scalar { .. }));
    assert!(matches!(spec.args[2].kind, ArgKind::Stream { .. }));
}

/// The port overrides a usable argument width. Check the resolved width
/// before either template does lane arithmetic.
#[test]
fn zero_width_ports_are_rejected_by_both_testbenches() {
    for (port, arg) in [("m_axi_a", "a"), ("s_axis_s", "s")] {
        let xml = KERNEL_XML.replace(
            "<args>",
            &format!(r#"<port name="{port}" dataWidth="0"/><args>"#),
        );
        let mut spec = metadata::xo::parse_kernel_xml(&xml).unwrap();
        spec.args[0].register = metadata::Register::Decoded(0x10);
        spec.args[1].register = metadata::Register::Decoded(0x1c);
        for render in [verilator_wrapper, xsim::render_tb] {
            let error = render(&spec, &CosimContext::default()).expect_err("zero data width");
            assert!(
                error
                    .to_string()
                    .contains(&format!("zero data width for argument {arg:?}")),
                "{error}"
            );
        }
    }
}

#[test]
fn axis_checks_follow_the_resolved_interface_and_xml_port_width() {
    let dir = tempfile::tempdir().unwrap();
    let xo = dir.path().join("kernel.xo");
    let xml = KERNEL_XML.replace(
        "<args>",
        r#"<port name="s_axis_s" mode="read_only" dataWidth="9"/><args>"#,
    );
    let rtl = |ports: &str| format!("module vadd({ports}); endmodule");
    let load = |ports: &str| {
        write_archive(&xo, &[("kernel.xml", &xml), ("vadd.sv", &rtl(ports))]);
        metadata::load_spec(&xo)
    };
    let (mut spec, _files) = load("input [8:0] S_AXIS_S_TDATA").unwrap();
    spec.args.drain(..2); // Only the stream has a DUT binding in this fixture.
    load("input [15:0] S_AXIS_S_TDATA, output S_AXIS_S_TREADY").unwrap();
    // Exponentiation is left to elaboration. The direction is still explicit.
    load("input [2**3:0] S_AXIS_S_TDATA").unwrap();
    load("output spare,\n`ifdef ALT\noutput\n`else\ninput [8:0]\n`endif\nS_AXIS_S_TDATA").unwrap();
    // Neither the direction nor the width of an inactive branch is proof.
    load("\n`ifdef ALT\noutput S_AXIS_S_TDATA\n`else\ninput [8:0] S_AXIS_S_TDATA\n`endif\n")
        .unwrap();
    for (ports, pin) in [
        ("output [2**3:0] S_AXIS_S_TDATA", "S_AXIS_S_TDATA"),
        ("input [7:0] S_AXIS_S_TDATA", "S_AXIS_S_TDATA"),
        ("input [16:0] S_AXIS_S_TDATA", "S_AXIS_S_TDATA"),
        (
            "input [8:0] S_AXIS_S_TDATA, output [1:0] S_AXIS_S_TREADY",
            "S_AXIS_S_TREADY",
        ),
        (
            "input [8:0] S_AXIS_S_TDATA, input S_AXIS_S_TREADY",
            "S_AXIS_S_TREADY",
        ),
    ] {
        let error = load(ports).unwrap_err().to_string();
        assert!(error.contains(pin), "{error}");

        // The DUT may change between loading the archive and rendering.
        std::fs::write(&spec.verilog_files[0], rtl(ports)).unwrap();
        for render in [verilator_wrapper, xsim::render_tb] {
            let err = render(&spec, &CosimContext::default()).unwrap_err();
            assert_eq!(err.to_string(), error);
        }
    }
}

#[test]
fn unusable_stream_depth_is_a_parse_error() {
    for depth in ["0", "bogus"] {
        let xml = KERNEL_XML.replace(r#"depth="16""#, &format!(r#"depth="{depth}""#));
        assert!(
            metadata::xo::parse_kernel_xml(&xml).is_err(),
            "depth={depth:?}"
        );
    }
}

/// A task graph shaped like the one `tapa pack` puts in the archive's
/// `tapa.json`: `cat`-tagged ports on the top task, with plural categories
/// fanning out per channel.
fn task_graph(ports: Vec<Port>) -> TaskGraph {
    let top = Task {
        readable_name: "vadd".into(),
        ports,
        ..tasks::task("vadd")
    };
    tasks::graph("vadd", Target::XilinxHls, [("vadd", top)])
}

fn port(name: &str, cat: ArgCategory, width: u32, chan_count: Option<u32>) -> Port {
    Port {
        chan_count,
        chan_size: chan_count
            .filter(|_| cat == ArgCategory::Mmap)
            .map(|_| 1024),
        stream_depth: (cat.is_stream() && !cat.is_frames()).then_some(16),
        mmap_addr_width: cat.is_mmap_like().then_some(64),
        ..tasks::port(name, cat, "int", width)
    }
}

/// Each expanded channel occupies one dense host argument slot in declaration order.
#[track_caller]
fn project(graph: &TaskGraph, names: &[&str]) -> KernelSpec {
    let spec = spec_from_task_graph(graph).expect("project");
    assert_eq!(spec.top_name, graph.top, "kernel name");
    assert_eq!(spec.mode, Mode::Hls, "HLS metadata");
    assert_eq!(spec.args.len(), names.len(), "expanded argument count");
    for (id, (arg, &name)) in spec.args.iter().zip(names).enumerate() {
        assert_eq!(
            (arg.id as usize, arg.name.as_str()),
            (id, name),
            "host argument {id}"
        );
    }
    spec
}

#[test]
fn project_hls_task_graph() {
    let mut ports = vec![
        port("a", ArgCategory::Mmap, 32, None),
        port("s", ArgCategory::Istream, 32, None),
        port("out", ArgCategory::Ostreams, 32, Some(2)),
    ];
    let spec = project(&task_graph(ports.clone()), &["a", "s_s", "out_0", "out_1"]);
    assert_eq!(spec.args[1].kind, PLAIN_INPUT);
    ports.push(port("n", ArgCategory::Scalar, 32, None));
    project(&task_graph(ports), &["a", "s_s", "out_0", "out_1", "n"]);
}

/// HLS 2025.2 renames a leaf pointer and its bus together. In an upper
/// task the same argument instead contributes a scalar address alongside
/// a fixed AXI master. Both packages use the same host buffer.
#[test]
fn hls_memory_signals_follow_the_top_task_level() {
    let mut graph = task_graph(vec![
        port("mem", ArgCategory::Scalar, 32, None),
        port("mem_offset", ArgCategory::Scalar, 32, None),
        port("MEM", ArgCategory::Mmap, 32, None),
    ]);
    for (level, bus, pins, address) in [
        (TaskLevel::Lower, "m_axi_MEM_r", "MEM_r_r", "MEM_r_r"),
        // Both direct spellings on a renamed master still use fixture order.
        (
            TaskLevel::Lower,
            "m_axi_MEM_r",
            "MEM_r_r, MEM_r_offset",
            "MEM_r_offset",
        ),
        (
            TaskLevel::Upper,
            "m_axi_MEM",
            "MEM_offset_r",
            "MEM_offset_r",
        ),
    ] {
        graph.tasks.get_mut("vadd").unwrap().level = level;
        let mut spec = spec_from_task_graph(&graph).unwrap();
        let mut ctx = CosimContext::new(&spec).unwrap();
        ctx.buffers.get_mut("MEM").unwrap().base_addr = 0x1234;
        let rtl = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(rtl.path(), format!(
            "module vadd(); output [63:0] {bus}_ARADDR; input [31:0] mem, mem_offset; input [63:0] {pins}; endmodule"
        )).unwrap();
        spec.verilog_files.push(rtl.path().to_owned());
        let tb = verilator_wrapper(&spec, &ctx).unwrap();
        assert_eq!(tb.matches(&format!("TAPA_COSIM_ACTIVE({bus},")).count(), 1);
        assert!(tb.contains(&format!(
            ".{address}(parameters_ready ? 64'h0000000000001234 : 0)"
        )));
        assert!(tb.contains(r#"tapa_axi_bind("MEM", 0, 64'h0000000000001234)"#));
    }
}

#[test]
fn hls_address_skips_source_stream_names_before_fifo_expansion() {
    let mut graph = task_graph(vec![
        port("data", ArgCategory::Mmap, 32, None),
        port("data_offset", ArgCategory::Istream, 32, None),
        port("data_offset_tapa", ArgCategory::Istreams, 32, Some(1)),
    ]);
    graph.tasks.get_mut("vadd").unwrap().level = TaskLevel::Upper;
    let mut spec = spec_from_task_graph(&graph).unwrap();
    let rtl = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        rtl.path(),
        "module vadd(
        input [63:0] data_offset_tapa_tapa, output [63:0] m_axi_data_ARADDR,
        input [32:0] data_offset_s_dout, data_offset_tapa_0_dout,
        input data_offset_s_empty_n, data_offset_tapa_0_empty_n,
        output data_offset_s_read, data_offset_tapa_0_read); endmodule",
    )
    .unwrap();
    spec.verilog_files.push(rtl.path().to_owned());
    let mut ctx = CosimContext::new(&spec).unwrap();
    ctx.buffers.get_mut("data").unwrap().base_addr = 0x1234;
    assert!(verilator_wrapper(&spec, &ctx)
        .unwrap()
        .contains(".data_offset_tapa_tapa(parameters_ready ? 64'h0000000000001234 : 0)"));
    assert!(xsim::render_tb(&spec, &ctx)
        .unwrap()
        .contains(".data_offset_tapa_tapa(64'h0000000000001234)"));
}

/// Every packed port must carry the cosim metadata that determines its
/// kernel argument shape. Silently substituting defaults would bind an old
/// archive against an interface its metadata does not describe.
#[test]
fn missing_cosim_port_metadata_is_an_archive_error() {
    let mut empty = port("unused", ArgCategory::Istreams, 32, Some(0));
    empty.stream_depth = None;
    let graph = task_graph(vec![empty, port("n", ArgCategory::Scalar, 32, None)]);
    let spec = spec_from_task_graph(&graph).expect("no stream requires a depth");
    assert_eq!(spec.args[0].name, "n");
    assert_eq!(spec.args[0].id, 0);
    for (mut port, field) in [
        (port("a", ArgCategory::Mmap, 512, None), "mmap_addr_width"),
        (port("s", ArgCategory::Istream, 32, None), "stream_depth"),
    ] {
        port.stream_depth = None;
        port.mmap_addr_width = None;
        let graph = task_graph(vec![port]);
        let err = spec_from_task_graph(&graph).expect_err("unstamped archive must be rejected");
        assert!(err.to_string().contains(field), "got {err}");
        assert!(
            err.to_string()
                .contains("archive predates cosim port metadata; re-run `tapa pack`"),
            "got {err}"
        );
    }
}

// Expected arguments for the ordinary, stamped HLS ports. Keep these
// independent of the graph fixture so both wire and typed inputs check them.
const PLAIN_MMAP: ArgKind = ArgKind::Mmap {
    data_width: 512,
    addr_width: 64,
    ring: false,
};
const PLAIN_INPUT: ArgKind = ArgKind::Stream {
    width: 32,
    depth: 16,
    dir: StreamDir::In,
};

/// A fan-out (`hmap` / plural streams) carries the port's stamped metadata
/// to every channel it spawns.
#[test]
fn stamped_metadata_propagates_across_fanout() {
    let mut hmap = port("mat_a", ArgCategory::Mmap, 512, Some(2));
    hmap.mmap_addr_width = Some(48);
    let mut streams = port("q", ArgCategory::Ostreams, 32, Some(2));
    streams.stream_depth = Some(4);
    let graph = task_graph(vec![
        hmap,
        port("vec_x", ArgCategory::Mmap, 512, None),
        streams,
        port("plain", ArgCategory::Istream, 32, None),
    ]);
    let spec = project(
        &graph,
        &["mat_a_0", "mat_a_1", "vec_x", "q_0", "q_1", "plain_s"],
    );
    let bank = ArgKind::Mmap {
        data_width: 512,
        addr_width: 48,
        ring: false,
    };
    let output = ArgKind::Stream {
        width: 32,
        depth: 4,
        dir: StreamDir::Out,
    };
    let kinds: Vec<_> = spec.args.iter().map(|a| &a.kind).collect();
    assert_eq!(
        kinds,
        [&bank, &bank, &PLAIN_MMAP, &output, &output, &PLAIN_INPUT],
        "every fan-out channel inherits its port's stamped value",
    );
}

/// The stamped values travel through the archive schema, not just hand-built
/// `Port`s: a `tapa.json` fragment carrying the fields projects them.
#[test]
fn stamped_metadata_survives_the_archive_json_round_trip() {
    let json = r#"{
        "top": "K", "target": "xilinx-hls",
        "tasks": {"K": {"level": "lower", "srcs": ["K.cpp"], "include_dirs": [], "defines": [], "synth": "hls",
            "readable_name": "K",
            "ports": [
                {"cat": "mmap", "name": "a", "type": "int*", "width": 512,
                 "mmap_addr_width": 64},
                {"cat": "istream", "name": "s", "type": "int", "width": 32,
                 "stream_depth": 16}
            ]}}
    }"#;
    let graph: TaskGraph = serde_json::from_str(json).expect("parse task graph");
    let spec = project(&graph, &["a", "s_s"]);
    assert_eq!(spec.args[0].kind, PLAIN_MMAP);
    assert_eq!(spec.args[1].kind, PLAIN_INPUT);
}

/// `async_mmap` binds exactly like `mmap`.
#[test]
fn async_mmap_binds_as_an_mmap() {
    let graph = task_graph(vec![port("a", ArgCategory::AsyncMmap, 32, None)]);
    let spec = project(&graph, &["a"]);
    assert!(matches!(spec.args[0].kind, ArgKind::Mmap { .. }));
}

/// An hmap shares one host buffer across indexed AXI masters.
#[test]
fn hmap_port_fans_out_one_arg_per_channel() {
    let graph = task_graph(vec![
        port("mat_a", ArgCategory::Mmap, 512, Some(2)),
        port("vec_x", ArgCategory::Mmap, 512, None),
        port("n", ArgCategory::Scalar, 32, None),
    ]);
    let spec = project(&graph, &["mat_a_0", "mat_a_1", "vec_x", "n"]);
    for arg in &spec.args[..2] {
        assert_eq!(arg.kind, PLAIN_MMAP);
    }
}

#[test]
fn single_channel_hmap_still_binds_an_indexed_arg() {
    let graph = task_graph(vec![port("mat_a", ArgCategory::Mmap, 512, Some(1))]);
    assert_eq!(project(&graph, &["mat_a_0"]).args[0].kind, PLAIN_MMAP);
}

/// On the wire an hmap is an mmap with a channel count and size.
#[test]
fn hmap_fans_out_when_read_from_archive_json() {
    let json = r#"{
        "top": "Gemv", "target": "xilinx-hls",
        "tasks": {"Gemv": {"level": "lower", "srcs": ["Gemv.cpp"], "include_dirs": [], "defines": [], "synth": "hls",
            "readable_name": "Gemv",
            "ports": [
                {"cat": "mmap", "name": "mat_a", "type": "int*", "width": 512,
                 "chan_count": 2, "chan_size": 131072, "mmap_addr_width": 64},
                {"cat": "mmap", "name": "vec_x", "type": "int*", "width": 512,
                 "mmap_addr_width": 64}
            ]}}
    }"#;
    let graph: TaskGraph = serde_json::from_str(json).expect("parse task graph");
    project(&graph, &["mat_a_0", "mat_a_1", "vec_x"]);
}

/// The literal `"hmap"` category is a frontend concept only: it never reaches
/// the archive schema, and `tapa-ir` must keep rejecting it loudly rather
/// than silently binding it as a plain mmap.
#[test]
fn hmap_category_is_rejected_by_the_schema() {
    let json = r#"{
        "top": "Gemv", "target": "xilinx-hls",
        "tasks": {"Gemv": {"level": "lower", "srcs": ["Gemv.cpp"], "include_dirs": [], "defines": [], "synth": "hls",
            "readable_name": "Gemv",
            "ports": [
                {"cat": "hmap", "name": "mat_a", "type": "int*", "width": 512,
                 "chan_count": 2, "chan_size": 131072}
            ]}}
    }"#;
    let err = serde_json::from_str::<TaskGraph>(json)
        .expect_err("the hmap wire category must be rejected");
    assert!(
        err.to_string().contains("unknown port category `hmap`"),
        "error must name the rejected category; got {err}",
    );
}

/// Direct imports must reject ambiguous fan-out before assigning host IDs.
#[test]
fn invalid_channel_counts_are_rejected() {
    for (cat, count) in [(ArgCategory::Mmap, Some(0)), (ArgCategory::Ostreams, None)] {
        let graph = task_graph(vec![port("mat_a", cat, 512, count)]);
        let err = spec_from_task_graph(&graph).expect_err("invalid channel count");
        assert!(err.to_string().contains("mat_a"), "{err}");
    }
}

/// A frontend `mmaps` lane keeps its RTL name even when another parameter
/// has that spelling. Cosimulation uses the name as its shared buffer key.
#[test]
fn expanded_mmaps_channels_use_rtl_names() {
    let mut graph = task_graph(vec![
        port("chan_0", ArgCategory::Mmap, 512, None),
        port("chan[0]", ArgCategory::Mmap, 512, None),
        port("chan[1]", ArgCategory::Mmap, 512, None),
        port("n", ArgCategory::Scalar, 64, None),
    ]);
    graph.tasks.get_mut("vadd").unwrap().level = TaskLevel::Upper;
    let spec = project(&graph, &["chan_0_tapa", "chan_0", "chan_1", "n"]);
    assert_eq!(spec.args[0].port.as_deref(), Some("m_axi_chan_0_tapa"));
}

#[test]
fn vitis_ring_binds_its_own_argument_beside_an_mmaps_lane() {
    let mut ring = port("a_0", ArgCategory::Istream, 32, None);
    ring.ring = Some(4);
    let mut graph = task_graph(vec![port("a[0]", ArgCategory::Mmap, 32, None), ring]);
    graph.target = Target::XilinxVitis;
    let top = graph.tasks.get_mut("vadd").unwrap();
    top.level = TaskLevel::Upper;
    top.tasks = serde_json::from_str(
        r#"{
        "Leaf":[{"args":{"q":{"arg":"a_0","cat":"istream"},
                         "out":{"arg":"a_0_tapa","cat":"ostream"}}}],
        "Sink":[{"position":1,"args":{"in":{"arg":"a_0_tapa","cat":"istream"}}}]
    }"#,
    )
    .unwrap();
    top.fifos = serde_json::from_str(
        r#"{
        "a_0":{"consumed_by":["Leaf",0]},
        "a_0_tapa":{"depth":4,"produced_by":["Leaf",0],"consumed_by":["Sink",0]}
    }"#,
    )
    .unwrap();
    let mut leaf = tasks::task("Leaf");
    let mut q = port("q", ArgCategory::Istream, 32, None);
    q.frame = Some(2);
    leaf.ports = vec![q, port("out", ArgCategory::Ostream, 32, None)];
    graph.tasks.insert("Leaf".into(), leaf);
    let mut sink = tasks::task("Sink");
    sink.ports.push(port("in", ArgCategory::Istream, 32, None));
    graph.tasks.insert("Sink".into(), sink);

    let source = graph.rings().pop().unwrap();
    let mut state = tapa_ir::WorkState::new(graph);
    let xml = r#"<kernel name="vadd">
        <arg id="1" name="a_0_tapa" addressQualifier="1" dataWidth="32"/>
        <arg id="0" name="a_0" addressQualifier="1" dataWidth="32"/>
    </kernel>"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vadd.xo");
    let load = |state: &tapa_ir::WorkState, xml: &str, slave: &str| {
        let json = serde_json::to_string(state).unwrap();
        write_archive(
            &path,
            &[
                ("kernel.xml", xml),
                ("tapa.json", &json),
                ("vadd_control_s_axi.v", slave),
            ],
        );
        metadata::load_spec(&path).unwrap().0
    };
    let spec = load(&state, xml, "");
    assert_eq!(spec.ring_ports().next(), Some((&spec.args[1], &source)));

    // Moving Sink to the AI Engine lifts the FIFO onto the first alias.
    state.graph.tasks.get_mut("Sink").unwrap().synth = SynthTarget::Aie;
    let xml = r#"<kernel name="vadd">
        <arg id="0" name="a_0" addressQualifier="1" dataWidth="32"/>
        <arg id="1" name="a_0_tapa_tapa" addressQualifier="1" type="tapa::stream&lt;int&gt;" dataWidth="32"/>
        <arg id="2" name="a_0_tapa" addressQualifier="4" dataWidth="32"/>
        <arg id="3" name="a_0_tapa_tapa_host_frames" addressQualifier="0" size="0x4"/>
        <arg id="4" name="a_0_tapa_tapa_kernel_frames" addressQualifier="0" size="0x4"/>
        <arg id="5" name="a_0_tapa_tapa_ring_shape" addressQualifier="0" size="0x8"/>
    </kernel>"#;
    // XRT sees just the XML. A pointer with these same control names is
    // still ordinary memory, even when its element type spells a stream.
    let controls = |xml| {
        let kernel = metadata::kernel_xml::parse(xml).unwrap();
        metadata::ring_args(&kernel.args).unwrap().1.len()
    };
    assert_eq!(controls(xml), 1);
    assert_eq!(controls(&xml.replace("&gt;", "&gt;*")), 0);
    let spec = load(
        &state,
        xml,
        "module vadd_control_s_axi;
        localparam ADDR_A_0_OFFSET_DATA_0 = 7'h10,
                   ADDR_A_0_TAPA_OFFSET_DATA_0 = 7'h1c,
                   ADDR_A_0_TAPA_HOST_FRAMES_DATA_0 = 7'h28,
                   ADDR_A_0_TAPA_KERNEL_FRAMES_DATA_0 = 7'h30,
                   ADDR_A_0_TAPA_RING_SHAPE_DATA_0 = 7'h40;
        endmodule",
    );
    assert_eq!(spec.ring_ports().next(), Some((&spec.args[1], &source)));
    assert!(!spec.ring_shell);
    let [HostTask::Inline { .. }, HostTask::Pl { .. }, HostTask::Aie { streams, .. }] =
        spec.host_tasks.as_slice()
    else {
        panic!("missing hybrid call sequence: {:?}", spec.host_tasks);
    };
    assert_eq!(streams, &[Some("a_0_tapa".into())]);
    assert_eq!(spec.args[1].decoded_offset(), Some(0x1c));
    assert_eq!(
        metadata::ring_args(&spec.args).unwrap().1[0]
            .each_ref()
            .map(metadata::ArgSpec::decoded_offset),
        [Some(0x28), Some(0x30), Some(0x40)]
    );

    for render in [verilator_wrapper, xsim::render_tb] {
        let mut ctx = CosimContext::new(&spec).unwrap();
        render(&spec, &ctx).expect("valid frame ring");
        ctx.scalars.insert(3, 4u32.to_le_bytes().to_vec());
        let error = render(&spec, &ctx).expect_err("host must not prefill the ring");
        assert!(
            error.to_string().contains("a_0_tapa_tapa_host_frames"),
            "{error}"
        );
        ctx.scalars.clear();
        let mut unclaimed = spec.clone();
        unclaimed.rings.clear();
        let error = render(&unclaimed, &ctx).expect_err("unclaimed ring");
        assert!(
            error.to_string().contains("disagree on frame rings"),
            "{error}"
        );
    }
}

/// The bracket collapsing applies to every category that can carry an
/// expanded name, not just mmaps -- a stream array's channel suffix is
/// appended to the *sanitized* base.
#[test]
fn expanded_stream_channels_use_rtl_names() {
    let graph = task_graph(vec![
        port("s[0]", ArgCategory::Istream, 32, None),
        port("q[1]", ArgCategory::Ostreams, 32, Some(2)),
    ]);
    project(&graph, &["s_0_s", "q_1_0", "q_1_1"]);
}

/// A stale report must not bypass the checks for conventional FIFO names.
/// The host drives a peek's data and availability without consuming it.
#[test]
fn hls_fifo_requires_a_handshake_and_allows_a_peek_without_read() {
    let graph = task_graph(vec![port("q", ArgCategory::Istream, 32, None)]);
    let mut spec = spec_from_task_graph(&graph).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let rtl = dir.path().join("vadd.v");
    // A same-stem header must not redirect the FIFO report lookup.
    let inc = dir.path().join("inc");
    std::fs::create_dir_all(&inc).unwrap();
    let header = inc.join("vadd.svh");
    std::fs::write(&header, "").unwrap();
    spec.verilog_files.extend([header, rtl.clone()]);
    for (data, peek) in [("q_s", "q_peek"), ("f", "p")] {
        if data == "f" {
            std::fs::write(
                rtl.with_extension(tapa_ir::port::FIFO_BINDINGS_EXTENSION),
                r#"{"q_s":{"primary":"f","peek":"p","writes":false}}"#,
            )
            .unwrap();
        }
        let module = format!(
            "module vadd(input [32:0] {data}_dout, {peek}_dout,
                input {data}_empty_n, input {peek}_empty_n, output {data}_read,
                input [32:0] q_V_dout, input q_V_empty_n, output q_V_read); endmodule"
        );
        for render in [verilator_wrapper, xsim::render_tb] {
            std::fs::write(&rtl, &module).unwrap();
            let tb = render(&spec, &CosimContext::default()).unwrap();
            assert!(tb.contains(&format!("{peek}_empty_n")));
            let partial = module.replace(&format!(", input {peek}_empty_n"), "");
            std::fs::write(&rtl, partial).unwrap();
            let tb = render(&spec, &CosimContext::default()).unwrap();
            assert!(!tb.contains(&format!("{peek}_dout")));
            // Verilator treats 2'b10 as true. XSim truncates it to zero.
            for pin in [format!("{data}_read"), format!("{peek}_empty_n")] {
                let wide = module.replace(&pin, &format!("[1:0] {pin}"));
                std::fs::write(&rtl, wide).unwrap();
                let error = render(&spec, &CosimContext::default()).unwrap_err();
                assert!(error.to_string().contains(&pin), "{error}");
            }
            // A complete q_V cannot compensate for the selected primary.
            for broken in [
                module.replace(&format!("input {data}_empty_n, "), ""),
                module.replacen("output", "input", 1),
            ] {
                std::fs::write(&rtl, broken).unwrap();
                let error = render(&spec, &CosimContext::default()).unwrap_err();
                assert!(error.to_string().contains("q_s_dout"), "{error}");
            }
        }
    }

    let report = rtl.with_extension(tapa_ir::port::FIFO_BINDINGS_EXTENSION);
    let entry = r#""q_s":{"primary":"f","peek":"f","writes":false}"#;
    // A shared primary and peek need just one set of drivers.
    std::fs::write(&report, format!("{{{entry}}}")).unwrap();
    std::fs::write(
        &rtl,
        "module vadd(input [32:0] f_dout, input f_empty_n, output f_read); endmodule",
    )
    .unwrap();
    for render in [verilator_wrapper, xsim::render_tb] {
        let tb = render(&spec, &CosimContext::default()).unwrap();
        assert!(tb.contains("f_dout"));
        // A binding report cannot give a scalar the same physical pin.
        for (pin, width) in [("f_dout", 32), ("f_empty_n", 1)] {
            let mut clash = spec.clone();
            clash.args.push(metadata::ArgSpec::new(
                1,
                pin.into(),
                ArgKind::Scalar { width },
            ));
            let error = render(&clash, &CosimContext::default()).unwrap_err();
            assert!(error.to_string().contains(pin), "{error}");
        }
    }
    // Even a complete final group cannot override an earlier binding.
    let first = entry.replace(r#""f""#, r#""g""#);
    std::fs::write(report, format!("{{{first},{entry}}}")).unwrap();
    let error = xsim::render_tb(&spec, &CosimContext::default()).unwrap_err();
    assert!(error.to_string().contains("duplicate key `q_s`"), "{error}");
}

#[test]
fn stream_arrays_keep_queue_names_and_bind_distinct_peek_groups() {
    use std::fmt::Write;
    use SynthTarget::{Hls, Ignore};
    for (target, order, [first, second, peek]) in [
        (Ignore, ["q", "q_peek"], ["q_0_s", "q_peek_0_s", "q_peek_0"]),
        (Hls, ["q", "q_peek"], ["q_0", "q_peek_0_r", "q_peek_0"]),
        (Hls, ["q_peek", "q"], ["q_0", "q_peek_0", "q_peek_0_r"]),
    ] {
        let mut graph = task_graph(vec![
            port(order[0], ArgCategory::Istreams, 32, Some(2)),
            port(order[1], ArgCategory::Istreams, 32, Some(2)),
            port("row", ArgCategory::Istreams, 32, Some(1)),
            port("row_0", ArgCategory::Istream, 32, None),
            port("tail", ArgCategory::Ostreams, 32, Some(1)),
        ]);
        graph.tasks.get_mut("vadd").unwrap().synth = target;
        let mut spec = spec_from_task_graph(&graph).unwrap();
        assert_eq!(
            spec.args[0].port.as_deref(),
            (target == Ignore).then_some(first)
        );
        let rtl = tempfile::NamedTempFile::new().unwrap();
        let mut src = String::from(
            "module vadd(); output [32:0] tail_s_din; output tail_s_write; input tail_s_full_n;\n",
        );
        let channels = [first, second, peek]
            .into_iter()
            .flat_map(|base| [base.to_owned(), base.replace("_0", "_1")]);
        for pin in channels.chain(["row_s", "row_peek", "row_0_s", "row_0_peek"].map(str::to_owned))
        {
            writeln!(
                src,
                "input [32:0] {pin}_dout; input {pin}_empty_n; output {pin}_read;"
            )
            .unwrap();
        }
        src.push_str("endmodule");
        std::fs::write(rtl.path(), src).unwrap();
        spec.verilog_files.push(rtl.path().to_owned());
        let tb = xsim::render_tb(&spec, &CosimContext::default()).unwrap();
        let (q, q_peek) = if order[0] == "q" { (0, 2) } else { (2, 0) };
        for port in [first, peek] {
            assert!(tb.contains(&format!(".{port}_dout(stream_token_{q})")));
        }
        assert!(tb.contains(&format!(".{first}_read(stream_ready_{q})")));
        assert!(tb.contains(&format!(".{peek}_empty_n(stream_valid_{q})")));
        assert!(tb.contains(&format!(".{second}_empty_n(stream_valid_{q_peek})")));
        assert_eq!(tb.matches(".q_peek_0_dout(").count(), 1);
        assert!(tb.contains(".row_peek_empty_n(stream_valid_4)"));
        assert!(tb.contains(".row_0_peek_empty_n(stream_valid_5)"));
        assert!(tb.contains(".tail_s_write(stream_valid_6)"));
    }
}

#[test]
fn missing_top_task_is_rejected() {
    let mut graph = task_graph(vec![]);
    graph.top = "nonexistent".to_owned();
    let err = spec_from_task_graph(&graph).expect_err("missing top must be rejected");
    assert!(
        err.to_string().contains("nonexistent"),
        "error must name the missing top task; got {err}",
    );
}

/// ZIP uses root metadata to select its loader. XO also accepts nested IP.
#[test]
fn archive_dispatch_respects_metadata_paths() {
    let dir = tempfile::tempdir().expect("tempdir");
    let load = |file: &str, entries: &[(&str, &str)]| {
        let path = dir.path().join(file);
        write_archive(&path, entries);
        metadata::load_spec(&path)
    };
    let state = |part: Option<&str>| {
        let mut state = tapa_ir::WorkState::new(task_graph(vec![]));
        state.flow.part_num = part.map(str::to_owned);
        serde_json::to_string(&state).expect("state JSON")
    };

    let part = "xcv80-lsva4737-2MHP-e-S";
    let (spec, extracted) = load(
        "vadd.zip",
        &[
            ("kernel.xml", KERNEL_XML),
            ("tapa.json", &state(Some(part))),
            ("impl/ip/hdl/vadd.v", "module vadd; endmodule\n"),
            ("impl/ip/kernel.xml", "<kernel name=\"inner\"/>"),
            ("impl/ip/tapa.json", "{}"),
        ],
    )
    .expect("load SLASH package");
    assert_eq!(spec.mode, Mode::Vitis);
    assert_eq!(spec.top_name, "vadd");
    assert_eq!(spec.args.len(), 3);
    assert_eq!(spec.part_num.as_deref(), Some(part));
    assert_eq!(spec.verilog_files.len(), 1);
    assert!(spec.verilog_files[0].starts_with(extracted.path()));

    let json = state(Some("part"));
    let (spec, _) = load(
        "vadd.zip",
        &[
            ("mykernel.xml", KERNEL_XML),
            ("rtl/vendor/kernel.xml", KERNEL_XML),
            ("tapa.json", &json),
            ("rtl/vendor/tapa.json", "{}"),
        ],
    )
    .expect("load HLS package");
    assert_eq!(spec.mode, Mode::Hls, "HLS metadata");

    let (spec, _) = load(
        "vadd.xo",
        &[("ip/kernel.xml", KERNEL_XML), ("ip/tapa.json", &json)],
    )
    .expect("load nested XO metadata");
    assert_eq!(spec.mode, Mode::Vitis);
    assert_eq!(spec.top_name, "vadd");
    assert_eq!(spec.part_num.as_deref(), Some("part"));

    let error =
        load("vadd.zip", &[("nottapa.json", &state(None))]).expect_err("package has no tapa.json");
    assert!(
        error.to_string().contains("no tapa.json"),
        "unexpected error: {error}"
    );
}

/// A helper can have the same argument names as the top. XML without
/// offsets would silently program the wrong registers if that helper won.
#[test]
fn control_registers_follow_the_simulated_module() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vadd.xo");
    let load = |top: &str, other: &str, declaration: &str| {
        let slave = format!(
            r"module Unused;
                localparam ADDR_N_0 = 8'h24;
                localparam ADDR_HELPER_0 = OTHER;
              endmodule
              module Local; endmodule
              module /* endmodule */ \Actual ;
                // 0x10 : Data signal of n
                if (1) localparam ADDR_N_0 = 8'h10;
                initial begin : helper localparam ADDR_N_0 = 8'h10; end
                localparam ADDR_N_OFFSET_DATA_0 = 8'h10;
                {declaration}
              endmodule"
        );
        write_archive(
            &path,
            &[
                ("kernel.xml", KERNEL_XML),
                ("top.v", top),
                ("s_axi_control.v", &slave),
                (
                    other,
                    "package Unrelated; localparam ADDR_N_0 = 8'h2c; endpackage
                     module Helper; localparam ADDR_N_0 = 8'h20; endmodule",
                ),
            ],
        );
        metadata::load_spec(&path).map(|(spec, _)| spec.args[1].decoded_offset().unwrap())
    };
    let top = "module Child; Helper h(); endmodule
             module vadd;
             `define OTHER Helper h();
             /* Helper h(); */ Actual #(.W(8)) u(); endmodule";
    let other = "vadd_control_s_axi.v";
    let literal = "localparam ADDR_N_0 = 8'h10;";
    assert_eq!(load(top, other, literal).unwrap(), 0x10);
    let array = "macromodule vadd; Actual u[0:0] (); endmodule";
    assert_eq!(load(array, other, literal).unwrap(), 0x10);
    // A helper instantiated beside the slave must not bring Unused into scope.
    let pair = "module vadd; Actual u(); Local local_inst(); endmodule";
    assert_eq!(load(pair, other, literal).unwrap(), 0x10);
    let pair = "module vadd; Actual u(); Unused h(); endmodule";
    assert!(load(pair, other, literal)
        .unwrap_err()
        .to_string()
        .contains("ambiguous control register maps"));
    assert_eq!(load("", other, literal).unwrap(), 0x20);
    let error = load("", "child_control_s_axi.v", literal).unwrap_err();
    assert!(error
        .to_string()
        .contains("ambiguous control register maps"));

    // A prefix, comment or the N_OFFSET alias would all give 0x10.
    let group = "localparam [7:0] ADDR_A_DATA_0=8'h24, ADDR_N_DATA_0=8'h10 + 12;";
    for rhs in ["12", "3 * 4", "(7 - 1) * 4 / 2"] {
        assert_eq!(load(top, other, &group.replace("12", rhs)).unwrap(), 0x1c);
    }
    for declaration in [
        "localparam _4 = 12, ADDR_N_0 = 8'h10 + _4;",
        "localparam [3:0] ADDR_N_0 = 8'h1c;",
        "localparam logic [7:0] ADDR_N_0 [0:1] = '{8'h1c,8'h20};",
        "localparam ADDR_N_DATA_0 = 8'h10;\n`ifdef ALT\nlocalparam ADDR_N_0 = 8'h1c;\n`endif",
        "localparam ADDR_N_DATA_0 = 8'h1c, ADDR_N_0 = 8'h10;",
    ] {
        let error = load(top, other, declaration).unwrap_err().to_string();
        assert!(
            error.contains("s_axi_control.v") && error.contains("ADDR_N_0"),
            "{error}"
        );
    }
}

/// HLS emits distinct registers even when folding case would bind two
/// scalars to one address. A stream reserves its name without occupying
/// a register, so the memory address must also skip its spelling.
#[test]
fn renamed_control_registers_bind_before_checking_xml_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Top.xo");
    let load = |offset: &str, extra: &str| {
        let xml = format!(
            r#"<root><kernel name="Top"><args>
  <arg name="a" addressQualifier="0" id="0" width="32"/>
  <arg name="mem_offset_tapa" addressQualifier="4" id="1" port="s_axis_s" dataWidth="32" depth="16"/>
  <arg name="A" addressQualifier="0" id="2" width="32" {offset}/>
  <arg name="A_r" addressQualifier="0" id="3" width="32"/>
  <arg name="mem" addressQualifier="1" id="4" port="m_axi_mem" dataWidth="32" offset="0x28"/>
  <arg name="mem_offset" addressQualifier="0" id="5" width="32" offset="0x34"/>
</args></kernel></root>"#
        );
        let slave = format!(
            "localparam
            ADDR_A_DATA_0     = 6'h10,
            ADDR_A_R1_DATA_0  = 6'h18,
            ADDR_A_R_R_DATA_0 = 6'h20,
            ADDR_MEM_OFFSET_TAPA_TAPA_DATA_0 = 6'h28,
            ADDR_MEM_OFFSET_DATA_0 = 6'h34;
            {extra}"
        );
        write_archive(
            &path,
            &[("kernel.xml", &xml), ("Top_control_s_axi.v", &slave)],
        );
        metadata::load_spec(&path)
    };
    let (spec, _files) = load("", "").unwrap();
    let mut ctx = CosimContext::new(&spec).unwrap();
    ctx.scalars
        .extend([(0, vec![1]), (2, vec![2]), (3, vec![3]), (5, vec![5])]);
    ctx.buffers.get_mut("mem").unwrap().base_addr = 0x1234;
    let tb = verilator::render_tb(&spec, &ctx).unwrap().wrapper;
    assert!(tb.contains("{ 32'h10, 32'h00000001 }"));
    assert!(tb.contains("{ 32'h18, 32'h00000002 }"));
    assert!(tb.contains("{ 32'h20, 32'h00000003 }"));
    assert!(tb.contains("{ 32'h28, 32'h00001234 }"));
    assert!(tb.contains("{ 32'h34, 32'h00000005 }"));

    // An extra register precludes inferring names in order. The stale
    // first comment must not override the decoded low-word address.
    let extra = "localparam ADDR_AUX_DATA_0 = 6'h3c;
        // 0x20 : Data signal of a_r1
        // 0x18 : Data signal of A_r1
        // 0x20 : Data signal of A_r_r";
    load(r#"offset="0x18""#, extra).unwrap();
    let err = load(r#"offset="0x10""#, extra).unwrap_err();
    assert!(err.to_string().contains("slave decodes it at 0x18"));
}

/// XRT writes an argument at its `kernel.xml` offset and the testbench where
/// the control slave decodes it, so a package whose two disagree must not
/// pass cosimulation. The slave is HLS's for an mmap, a `tapa::u<80>` (three
/// data words) and an `int`; the bad `kernel.xml` gives the `tapa::u<80>`
/// four words, as TAPA once did, which puts the `int` one word too far.
/// The mmap's address and scalar have separate registers even when their
/// kernel argument names coincide, as for an array lane and a scalar.
#[test]
fn kernel_xml_offsets_must_match_the_control_slave() {
    const SLAVE: &str = "localparam\n    ADDR_A_OFFSET_DATA_0 = 6'h10,\n    \
                         ADDR_A_DATA_0 = 6'h1c,\n    ADDR_B_DATA_0 = 6'h2c;\n";
    let dir = tempfile::tempdir().expect("tempdir");
    let package = |b_offset: &str, slave: &str| {
        let path = dir.path().join(format!("Top-{b_offset}.xo"));
        let xml = format!(
            r#"<?xml version="1.0"?>
<root>
  <kernel name="Top">
    <args>
      <arg name="a" addressQualifier="1" id="0" port="m_axi_a" size="0x8" offset="0x10" hostSize="0x8" type="uint64_t*"/>
      <arg name="a" addressQualifier="0" id="1" port="s_axi_control" size="0xc" offset="0x1c" hostSize="0x10" type="tapa::u&lt;80&gt;"/>
      <arg name="b" addressQualifier="0" id="2" port="s_axi_control" size="0x4" offset="{b_offset}" hostSize="0x4" type="int"/>
    </args>
  </kernel>
</root>"#
        );
        write_archive(
            &path,
            &[
                ("kernel.xml", &xml),
                ("ip/hdl/verilog/Top_control_s_axi.v", slave),
            ],
        );
        path
    };

    // Agreement with XML alone cannot make a write to interrupt state,
    // the mmap's high word or the last word of the 80-bit scalar safe.
    for offset in [0x08, 0x14, 0x24, 0x2d] {
        let slave = SLAVE.replace("6'h2c", &format!("6'h{offset:x}"));
        let (spec, _work) = metadata::load_spec(&package(&format!("{offset:#x}"), &slave)).unwrap();
        for render in [verilator_wrapper, xsim::render_tb] {
            let error = render(&spec, &CosimContext::default())
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("`b`") && error.contains(&format!("{offset:#x}")),
                "{error}"
            );
        }
    }
    metadata::load_spec(&package("0x2c", SLAVE)).expect("offsets agree");
    let error = metadata::load_spec(&package("0x30", SLAVE))
        .expect_err("a kernel.xml offset the slave does not decode must be rejected");
    let message = error.to_string();
    for part in ["\"b\"", "0x30", "0x2c"] {
        assert!(message.contains(part), "{part} missing from: {message}");
    }
}
